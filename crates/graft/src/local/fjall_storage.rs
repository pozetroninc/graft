use std::{collections::BTreeMap, fmt::Debug, ops::RangeInclusive, path::Path, sync::Arc};

use crate::{
    core::{
        LogId, PageCount, PageIdx, SegmentId, VolumeId,
        checksum::{Checksum, ChecksumBuilder},
        commit::{Commit, LeafHashIndex, SegmentIdx, SegmentRangeRef},
        commit_hash::CommitHash,
        logref::LogRef,
        lsn::{LSN, LSNRangeExt, LSNSet},
        page::Page,
        pageset::PageSet,
    },
    local::fjall_storage::{
        fjall_typed::{ReadableExt, TypedIter, TypedKeyspace, TypedValIter, WriteBatchExt},
        keys::PageVersion,
        values::{LogIntegrity, PageLeaf, StoredCommit},
    },
};
use bytestring::ByteString;
use fjall::{Database, KeyspaceCreateOptions, KvSeparationOptions, OwnedWriteBatch};
use parking_lot::{Mutex, MutexGuard};
use splinter_rs::Splinter;
use thin_vec::thin_vec;
use tryiter::TryIteratorExt;

use crate::{
    LogicalErr,
    local::fjall_storage::keys::PageKey,
    snapshot::Snapshot,
    volume::{PendingCommit, SyncPoint, Volume},
};

mod fjall_repr;
mod fjall_typed;
mod keys;
mod values;

#[derive(Debug, thiserror::Error)]
pub enum FjallStorageErr {
    #[error("Fjall error: {0}")]
    FjallErr(#[from] fjall::Error),

    #[error("Failed to decode key: {0}")]
    DecodeErr(#[from] fjall_repr::DecodeErr),

    #[error("I/O Error: {0}")]
    IoErr(#[from] std::io::Error),

    #[error("batch commit precondition failed")]
    BatchPreconditionErr,

    #[error(transparent)]
    LogicalErr(#[from] LogicalErr),
}

struct Keyspaces {
    /// This keyspace maps tags to volumes
    tags: TypedKeyspace<ByteString, VolumeId>,

    /// This keyspace stores state regarding each `Volume`
    /// keyed by its `VolumeId`
    volumes: TypedKeyspace<VolumeId, Volume>,

    /// This keyspace is an index tracking which LSNs are checkpoints.
    checkpoints: TypedKeyspace<LogRef, ()>,

    log_integrity: TypedKeyspace<LogId, LogIntegrity>,

    /// This keyspace stores commits
    log: TypedKeyspace<LogRef, StoredCommit>,

    /// This keyspace is an index mapping pages to the latest commit that
    /// modified said page.
    page_versions: TypedKeyspace<PageVersion, PageLeaf>,

    /// This keyspace stores Pages
    pages: TypedKeyspace<PageKey, Page>,
}

impl Keyspaces {
    fn open(db: &fjall::Database) -> Result<Self, FjallStorageErr> {
        Ok(Self {
            tags: TypedKeyspace::open(db, "tags", Default::default)?,
            volumes: TypedKeyspace::open(db, "volumes", Default::default)?,
            checkpoints: TypedKeyspace::open(db, "checkpoints", Default::default)?,
            log_integrity: TypedKeyspace::open(db, "log_integrity", Default::default)?,
            log: TypedKeyspace::open(db, "log", Default::default)?,
            page_versions: TypedKeyspace::open(db, "page_versions", Default::default)?,
            pages: TypedKeyspace::open(db, "pages", || {
                KeyspaceCreateOptions::default()
                    .with_kv_separation(Some(KvSeparationOptions::default()))
            })?,
        })
    }
}

pub struct FjallStorage {
    db: fjall::Database,
    ks: Keyspaces,

    /// Must be held while performing read+write transactions.
    /// Read-only and write-only transactions don't need to hold the lock as
    /// long as they are safe:
    /// To make read-only txns safe, use the same snapshot for all reads
    /// To make write-only txns safe, they must be monotonic
    lock: Mutex<()>,

    /// One lock per volume, held across a whole push or pull. Both span
    /// network I/O and act on the volume's pending commit, so they must not
    /// interleave: a pull could otherwise treat a push that is still in
    /// flight as failed and clear its pending record.
    sync_locks: Mutex<std::collections::HashMap<VolumeId, Arc<tokio::sync::Mutex<()>>>>,
}

impl Debug for FjallStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FjallStorage").finish()
    }
}

impl FjallStorage {
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self, FjallStorageErr> {
        Self::open_from_builder(Database::builder(path))
    }

    pub fn open_temporary() -> Result<Self, FjallStorageErr> {
        let path = tempfile::tempdir()?.keep();
        Self::open_from_builder(Database::builder(path).temporary(true))
    }

    fn open_from_builder(
        builder: fjall::DatabaseBuilder<Database>,
    ) -> Result<Self, FjallStorageErr> {
        let db = builder.open()?;
        let ks = Keyspaces::open(&db)?;
        Ok(Self {
            db,
            ks,
            lock: Default::default(),
            sync_locks: Default::default(),
        })
    }

    /// The lock serialising push and pull for one volume.
    pub(crate) fn volume_sync_lock(&self, vid: &VolumeId) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.sync_locks.lock();
        // Drop locks nobody holds or waits on, so the map does not grow with
        // every volume ever synced. This runs under the registry lock, so two
        // operations on one volume still share one mutex.
        locks.retain(|other, lock| other == vid || Arc::strong_count(lock) > 1);
        locks.entry(vid.clone()).or_default().clone()
    }

    pub(crate) fn read(&self) -> ReadGuard<'_> {
        ReadGuard::open(self)
    }

    pub(crate) fn batch(&self) -> WriteBatch<'_> {
        WriteBatch::open(self)
    }

    /// Open a read + write txn on storage.
    /// The returned object holds a lock, any subsequent calls to `read_write`
    /// will block.
    pub(crate) fn read_write(&self) -> ReadWriteGuard<'_> {
        ReadWriteGuard::open(self)
    }

    pub fn write_page(
        &self,
        sid: SegmentId,
        pageidx: PageIdx,
        page: Page,
    ) -> Result<(), FjallStorageErr> {
        self.ks.pages.insert(PageKey::new(sid, pageidx), page)
    }

    /// Test-only: find the segment ID containing a page in a snapshot, then
    /// overwrite it with the given page data. Returns true if the page was
    /// found and corrupted.
    #[cfg(feature = "testutil")]
    pub fn corrupt_page(
        &self,
        snapshot: &crate::snapshot::Snapshot,
        pageidx: PageIdx,
        corrupt_page: Page,
    ) -> Result<bool, FjallStorageErr> {
        let reader = self.read();
        if let Some(commit) = reader.search_page(snapshot, pageidx)? {
            if let Some(idx) = commit.segment_idx() {
                self.write_page(idx.sid().clone(), pageidx, corrupt_page)?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn remove_page(&self, sid: SegmentId, pageidx: PageIdx) -> Result<(), FjallStorageErr> {
        self.ks.pages.remove(PageKey::new(sid, pageidx))
    }

    pub fn remove_page_range(
        &self,
        sid: &SegmentId,
        pages: RangeInclusive<PageIdx>,
    ) -> Result<(), FjallStorageErr> {
        // PageKeys are stored in descending order
        let keyrange =
            PageKey::new(sid.clone(), *pages.end())..=PageKey::new(sid.clone(), *pages.start());
        let mut batch = self.db.batch();
        let mut iter = self.db.snapshot().range(&self.ks.pages, keyrange);
        while let Some((key, _)) = iter.try_next()? {
            batch.remove_typed(&self.ks.pages, key);
        }
        batch.commit()?;
        Ok(())
    }

    pub fn tag_delete(&self, tag: &str) -> Result<(), FjallStorageErr> {
        self.ks.tags.remove(tag.into())
    }

    pub fn volume_delete(&self, vid: &VolumeId) -> Result<(), FjallStorageErr> {
        // An older store may hold a log's boundary only on a volume record.
        // Move it to the per-log record in the same batch as the delete.
        let writer = self.read_write();
        let mut batch = self.batch();
        if let Some(volume) = writer.read.snapshot.get(&self.ks.volumes, vid)? {
            writer.stage_log_boundary(&mut batch, &volume.remote, None)?;
        }
        batch.batch.remove_typed(&self.ks.volumes, vid.clone());
        batch.commit()
    }

    pub fn volume_from_logref(
        &self,
        logref: LogRef,
        require_leaf_hashes: bool,
    ) -> Result<Option<Volume>, FjallStorageErr> {
        let Some(page_count) = self.read().page_count(&logref.log, logref.lsn)? else {
            return Ok(None);
        };
        // A volume's own local log holds unpushed writes, which have no
        // remote binding to require.
        let reader = self.read();
        let mut is_local = false;
        for volume in reader.iter_volumes() {
            is_local |= volume?.local == logref.log;
        }
        drop(reader);
        let lsns = LSN::FIRST..=logref.lsn;
        let snapshot = if is_local {
            Snapshot::new_local(logref.log, lsns, page_count)
        } else {
            Snapshot::new(logref.log, lsns, page_count)
        };
        self.volume_from_snapshot(&snapshot, require_leaf_hashes)
            .map(Some)
    }

    /// Forks a snapshot into a new volume.
    ///
    /// Each source commit is checked under its own identity and the policy of
    /// its log before it is copied, so a fork never carries over history the
    /// source would refuse to serve.
    pub fn volume_from_snapshot(
        &self,
        snapshot: &Snapshot,
        require_leaf_hashes: bool,
    ) -> Result<Volume, FjallStorageErr> {
        let volume = Volume::new_random();
        let reader = self.read();
        let commits = reader.commits(snapshot).collect::<Result<Vec<_>, _>>()?;
        let mut lsn = LSN::FIRST.checked_add(commits.len() as u64).unwrap();
        let mut batch = self.batch();
        for commit in commits {
            lsn = lsn.checked_prev().unwrap();
            commit.verify_leaf_index(reader.required_from(
                snapshot,
                &commit.log,
                require_leaf_hashes,
            )?)?;
            // The commit hash covers the log and LSN, so it is rebuilt for the
            // fork. A rebound Merkle commit is a checked binding and is stored
            // like a fetched one.
            let commit = commit.rebind(volume.local.clone(), lsn)?;
            let verified = !commit.leaf_hashes.is_empty();
            batch.store_commit(commit, verified);
        }
        batch.write_volume(volume.clone());
        batch.commit()?;
        Ok(volume)
    }
}

#[derive(Debug, Clone)]
pub(crate) enum PageHashes {
    Inline(LeafHashIndex),
    Indexed(LogRef),
}

impl StoredCommit {
    pub(crate) fn has_leaf_hashes(&self) -> bool {
        if self.verified {
            self.header.nonempty_segment().is_some()
        } else {
            !self.header.leaf_hashes.is_empty()
        }
    }

    pub(crate) fn page_hashes(&self) -> PageHashes {
        if self.verified {
            PageHashes::Indexed(self.header.logref())
        } else {
            PageHashes::Inline(self.header.leaf_hashes.clone())
        }
    }
}

impl PageHashes {
    pub(crate) fn verify_page(
        &self,
        reader: &ReadGuard<'_>,
        sid: &SegmentId,
        pageidx: PageIdx,
        page: &Page,
    ) -> Result<(), FjallStorageErr> {
        match self {
            Self::Inline(leaves) => leaves.verify_page(sid, pageidx, page)?,
            Self::Indexed(commit) => {
                let hash = reader.page_leaf(commit, sid, pageidx)?;
                LeafHashIndex::verify_hash(sid, pageidx, page, hash)?;
            }
        }
        Ok(())
    }
}

pub struct ReadGuard<'a> {
    storage: &'a FjallStorage,
    snapshot: fjall::Snapshot,
}

impl<'a> ReadGuard<'a> {
    fn open(storage: &'a FjallStorage) -> Self {
        let snapshot = storage.db.snapshot();
        Self { storage, snapshot }
    }

    fn ks(&self) -> &'a Keyspaces {
        &self.storage.ks
    }

    pub fn iter_tags(&self) -> TypedIter<ByteString, VolumeId> {
        self.snapshot.iter(&self.ks().tags)
    }

    pub fn tag_exists(&self, tag: &str) -> Result<bool, FjallStorageErr> {
        self.snapshot.contains_key(&self.ks().tags, tag)
    }

    pub fn get_tag(&self, tag: &str) -> Result<Option<VolumeId>, FjallStorageErr> {
        self.snapshot.get(&self.ks().tags, tag)
    }

    /// Lookup the latest LSN for a Log
    pub fn latest_lsn(&self, log: &LogId) -> Result<Option<LSN>, FjallStorageErr> {
        Ok(self
            .snapshot
            .prefix(&self.ks().log, log)
            .keys()
            .try_next()?
            .map(|logref| logref.lsn))
    }

    /// Retrieve the LSN of the most recent checkpoint as of the provided LSN.
    pub fn checkpoint_for(&self, log: &LogId, lsn: LSN) -> Result<Option<LSN>, FjallStorageErr> {
        // The checkpoint index orders LSNs in reverse, thus we need to search
        // from the provided LSN back to the first LSN
        let high = LogRef::new(log.clone(), lsn);
        let low = LogRef::new(log.clone(), LSN::FIRST);
        Ok(self
            .snapshot
            .range(&self.ks().checkpoints, high..=low)
            .keys()
            .try_next()?
            .map(|lr| lr.lsn))
    }

    pub fn iter_volumes(&self) -> TypedValIter<VolumeId, Volume> {
        self.snapshot.iter(&self.ks().volumes).values()
    }

    pub(crate) fn with_log_boundary(&self, mut volume: Volume) -> Result<Volume, FjallStorageErr> {
        if let Some(record) = self
            .snapshot
            .get(&self.ks().log_integrity, &volume.remote)?
        {
            volume.leaf_hash_min_lsn = record.leaf_hash_min_lsn;
        }
        Ok(volume)
    }

    pub fn volume_exists(&self, vid: &VolumeId) -> Result<bool, FjallStorageErr> {
        self.snapshot.contains_key(&self.ks().volumes, vid)
    }

    pub fn volume(&self, vid: &VolumeId) -> Result<Volume, FjallStorageErr> {
        self.snapshot
            .get(&self.ks().volumes, vid)?
            .ok_or_else(|| LogicalErr::VolumeNotFound(vid.clone()).into())
    }

    /// Check if the provided Snapshot is logically equal to the latest snapshot
    /// for the specified Volume.
    pub fn is_latest_snapshot(
        &self,
        vid: &VolumeId,
        snapshot: &Snapshot,
    ) -> Result<bool, FjallStorageErr> {
        let volume = self.volume(vid)?;
        let latest_local = self.latest_lsn(&volume.local)?;
        let expected_remote = volume.sync().map(|s| s.remote);

        // if the snapshot is empty, so must be the volume
        if snapshot.is_empty() {
            return Ok(latest_local.is_none() && volume.sync().is_none());
        }

        let mut found_remote = false;

        for logref in snapshot.iter() {
            if logref.log == volume.local {
                // if the snapshot references the local log, it must be the latest LSN
                if Some(*logref.lsns.end()) != latest_local {
                    return Ok(false);
                }
            } else if logref.log == volume.remote {
                found_remote = true;
                // if the snapshot references the remote, it must be the expected LSN from the sync point
                if Some(*logref.lsns.end()) != expected_remote {
                    return Ok(false);
                }
            } else {
                // snapshot references log from another volume
                return Ok(false);
            }
        }

        // make sure we find the remote if we expect to be based on a remote
        Ok(found_remote == expected_remote.is_some())
    }

    /// Load the most recent Snapshot for a Volume.
    pub fn snapshot(&self, vid: &VolumeId) -> Result<Snapshot, FjallStorageErr> {
        let volume = self.volume(vid)?;

        let remote_lsn = volume.sync().map(|s| s.remote);
        let local_watermark = volume.sync().and_then(|s| s.local_watermark);

        // IMPORTANT: we only can use the local log if the local watermark is
        // strictly earlier than the latest local LSN. If they are equal, then
        // the local log has been entirely pushed to the remote, and we should
        // only read from the remote log.
        if let Some(stored) = self.latest_header(&volume.local)?
            && local_watermark < Some(stored.header.lsn)
        {
            let latest = stored.header;
            let local_lsns = if let Some(local_watermark) = local_watermark {
                // if we have a local watermark, then the local lsn range should
                // be from local_watermark.next() to latest.
                // this is correct because:
                // 1. the local watermark represents the last commit that was successfully pushed to the remote
                // 2. we already verified that the local_watermark comes
                // strictly before the latest lsn in the previous if statement
                assert!(local_watermark < latest.lsn, "BUG: invariant violation");
                local_watermark.next()..=latest.lsn
            } else {
                // if we don't have a local watermark, but we do have a latest
                // LSN, then we want to include the whole local commit log in
                // the snapshot
                LSN::FIRST..=latest.lsn
            };

            let mut snapshot = Snapshot::new_local(volume.local, local_lsns, latest.page_count);
            if let Some(lsn) = remote_lsn {
                snapshot.append(volume.remote, LSN::FIRST..=lsn);
            }
            Ok(snapshot)
        } else if let Some(remote_lsn) = remote_lsn
            && let Some(page_count) = self.page_count(&volume.remote, remote_lsn)?
        {
            Ok(Snapshot::new(
                volume.remote,
                LSN::FIRST..=remote_lsn,
                page_count,
            ))
        } else {
            Ok(Snapshot::empty())
        }
    }

    /// Lookup the latest commit for a Log
    pub fn latest_commit(&self, log: &LogId) -> Result<Option<Commit>, FjallStorageErr> {
        self.latest_header(log)?
            .map(|stored| self.full_commit(stored))
            .transpose()
    }

    fn latest_header(&self, log: &LogId) -> Result<Option<StoredCommit>, FjallStorageErr> {
        self.snapshot
            .prefix(&self.ks().log, log)
            .values()
            .try_next()
    }

    pub(crate) fn commit_header(&self, key: &LogRef) -> Result<StoredCommit, FjallStorageErr> {
        self.snapshot
            .get(&self.ks().log, key)?
            .ok_or_else(|| LogicalErr::InvalidMerkleCommit { commit: key.clone() }.into())
    }

    fn page_leaf(
        &self,
        commit: &LogRef,
        sid: &SegmentId,
        pageidx: PageIdx,
    ) -> Result<[u8; 32], FjallStorageErr> {
        self.snapshot
            .get_owned(
                &self.ks().page_versions,
                PageVersion::new(commit.log.clone(), pageidx, commit.lsn),
            )?
            .filter(|value| value.sid.as_ref() == Some(sid))
            .map(|value| value.hash)
            .ok_or_else(|| LogicalErr::MissingLeafHash { sid: sid.clone(), pageidx }.into())
    }

    fn full_commit(&self, stored: StoredCommit) -> Result<Commit, FjallStorageErr> {
        let mut commit = stored.header;
        if stored.verified
            && let Some(idx) = commit.nonempty_segment()
        {
            let key = commit.logref();
            let leaves = idx
                .pageset
                .iter()
                .map(|pageidx| Ok((pageidx, self.page_leaf(&key, &idx.sid, pageidx)?)))
                .collect::<Result<Vec<_>, FjallStorageErr>>()?;
            commit.leaf_hashes = LeafHashIndex::new(&leaves);
        }
        Ok(commit)
    }

    /// Retrieve a specific commit, including its original leaf index.
    pub fn get_commit(&self, log: &LogId, lsn: LSN) -> Result<Option<Commit>, FjallStorageErr> {
        self.snapshot
            .get_owned(&self.ks().log, LogRef::new(log.clone(), lsn))?
            .map(|stored| self.full_commit(stored))
            .transpose()
    }

    /// Iterates through all of the commits reachable by the provided `Snapshot`
    /// from the newest to oldest commit.
    pub fn commits(
        &self,
        snapshot: &Snapshot,
    ) -> impl Iterator<Item = Result<Commit, FjallStorageErr>> {
        self.commit_headers(snapshot)
            .map(|stored| self.full_commit(stored?))
    }

    pub(crate) fn commit_headers(
        &self,
        snapshot: &Snapshot,
    ) -> impl Iterator<Item = Result<StoredCommit, FjallStorageErr>> {
        snapshot.iter().flat_map(move |entry| {
            // the snapshot range is in the form `low..=high` but the log orders
            // LSNs in reverse. thus we need to flip the range when passing it
            // down to the underlying scan.
            let low = entry.start_ref();
            let high = entry.end_ref();
            let range = high..=low;
            self.snapshot.range(&self.ks().log, range).values()
        })
    }

    /// Produce an iterator of `SegmentIdx`s along with the pages we need from the segment.
    /// Collectively provides full coverage of the pages visible to a snapshot.
    pub fn iter_visible_pages(
        &self,
        snapshot: &Snapshot,
    ) -> impl Iterator<Item = Result<(SegmentIdx, PageSet), FjallStorageErr>> {
        // the set of pages we are searching for.
        // we remove pages from this set as we iterate through commits.
        let mut pages = PageSet::from_range(PageIdx::FIRST..=PageIdx::LAST);

        self.commit_headers(snapshot).try_filter_map(move |stored| {
            let commit = stored.header;
            // if we have found all pages, we are done
            if pages.is_empty() {
                return Ok(None);
            }

            if let Some(idx) = commit.segment_idx {
                let mut commit_pages = idx.pageset.clone();

                if commit_pages.last().map(|idx| idx.pages()) > Some(snapshot.page_count) {
                    // truncate any pages in this commit that extend beyond the page count
                    commit_pages.truncate(snapshot.page_count);
                }

                // figure out which pages we need from this commit
                let outstanding = pages.cut(&commit_pages);

                if !outstanding.is_empty() {
                    return Ok(Some((idx, outstanding)));
                }
            }

            Ok(None)
        })
    }

    /// Given a range of LSNs for a particular Log, returns the set of LSNs we have
    pub fn lsns(&self, log: &LogId, lsns: &RangeInclusive<LSN>) -> Result<LSNSet, FjallStorageErr> {
        // lsns is in the form `low..=high` but the log orders
        // LSNs in reverse. thus we need to flip the range
        let low = LogRef::new(log.clone(), *lsns.start());
        let high = LogRef::new(log.clone(), *lsns.end());
        let range = high..=low;
        self.snapshot
            .range(&self.ks().log, range)
            .keys()
            .map_ok(|key| Ok(key.lsn()))
            .collect()
    }

    /// The LSN from which commits on `log` must carry a Merkle binding, as
    /// seen through `snapshot`. The snapshot's own local log has no
    /// requirement; a remote log uses strict mode or its stored boundary.
    pub(crate) fn required_from(
        &self,
        snapshot: &Snapshot,
        log: &LogId,
        require_leaf_hashes: bool,
    ) -> Result<Option<LSN>, FjallStorageErr> {
        if snapshot.is_local_log(log) {
            Ok(None)
        } else if require_leaf_hashes {
            Ok(Some(LSN::FIRST))
        } else {
            self.log_boundary(log)
        }
    }

    pub(crate) fn log_boundary(&self, log: &LogId) -> Result<Option<LSN>, FjallStorageErr> {
        match self.snapshot.get(&self.ks().log_integrity, log)? {
            Some(record) => Ok(record.leaf_hash_min_lsn),
            None => {
                // Re-read under the write lock before recording the migration.
                // Another fetch may already have established an earlier boundary.
                let writer = self.storage.read_write();
                let mut batch = self.storage.batch();
                let boundary = writer.stage_log_boundary(&mut batch, log, None)?;
                batch.commit()?;
                Ok(boundary)
            }
        }
    }

    // Earlier stores kept the boundary on each volume. Some fetch paths only
    // wrote commits, even for logs with no associated volume.
    fn legacy_log_boundary(&self, log: &LogId) -> Result<Option<LSN>, FjallStorageErr> {
        let mut boundary = None;
        for volume in self.iter_volumes() {
            let volume = volume?;
            if volume.remote == *log {
                boundary = boundary.into_iter().chain(volume.leaf_hash_min_lsn).min();
            }
        }
        let first = self.first_matching_lsn(log, |stored| {
            stored.has_leaf_hashes() || stored.header.leaf_hashes_required
        })?;
        Ok(boundary.into_iter().chain(first).min())
    }

    /// Find the first (lowest) LSN on a log that has non-empty leaf hashes.
    pub fn first_lsn_with_leaf_hashes(&self, log: &LogId) -> Result<Option<LSN>, FjallStorageErr> {
        self.first_matching_lsn(log, StoredCommit::has_leaf_hashes)
    }

    fn first_matching_lsn(
        &self,
        log: &LogId,
        predicate: impl Fn(&StoredCommit) -> bool,
    ) -> Result<Option<LSN>, FjallStorageErr> {
        for commit in self.snapshot.prefix(&self.ks().log, log).values().rev() {
            let commit = commit?;
            if predicate(&commit) {
                return Ok(Some(commit.header.lsn));
            }
        }
        Ok(None)
    }

    pub fn search_page(
        &self,
        snapshot: &Snapshot,
        pageidx: PageIdx,
    ) -> Result<Option<Commit>, FjallStorageErr> {
        match self.search_page_version(snapshot, pageidx)? {
            Some((key, _)) => self.full_commit(self.commit_header(&key)?).map(Some),
            None => Ok(None),
        }
    }

    pub(crate) fn search_page_version(
        &self,
        snapshot: &Snapshot,
        pageidx: PageIdx,
    ) -> Result<Option<(LogRef, PageLeaf)>, FjallStorageErr> {
        for entry in snapshot.iter() {
            let log = &entry.log;
            let lsns = &entry.lsns;
            // the snapshot range is in the form `low..=high` but the page
            // version index orders LSNs in reverse. thus we need to flip the
            // range when passing it down to the underlying scan.
            let low = PageVersion::new(log.clone(), pageidx, *lsns.start());
            let high = PageVersion::new(log.clone(), pageidx, *lsns.end());

            if let Some((version, leaf)) = self
                .snapshot
                .range(&self.ks().page_versions, high..=low)
                .try_next()?
            {
                return Ok(Some((LogRef::new(version.log, version.lsn), leaf)));
            }
        }
        Ok(None)
    }

    pub fn has_page(&self, sid: SegmentId, pageidx: PageIdx) -> Result<bool, FjallStorageErr> {
        self.snapshot
            .contains_key(&self.ks().pages, &PageKey::new(sid, pageidx))
    }

    pub fn read_page(
        &self,
        sid: SegmentId,
        pageidx: PageIdx,
    ) -> Result<Option<Page>, FjallStorageErr> {
        self.snapshot
            .get_owned(&self.ks().pages, PageKey::new(sid, pageidx))
    }

    /// Retrieve the `PageCount` of a Volume at a particular LSN.
    pub fn page_count(&self, log: &LogId, lsn: LSN) -> Result<Option<PageCount>, FjallStorageErr> {
        Ok(self
            .snapshot
            .get_owned(&self.ks().log, LogRef::new(log.clone(), lsn))?
            .map(|c| c.header.page_count))
    }

    pub fn checksum(&self, snapshot: &Snapshot) -> Result<Checksum, FjallStorageErr> {
        let mut builder = ChecksumBuilder::new();
        let mut iter = self.iter_visible_pages(snapshot);
        while let Some((idx, pageset)) = iter.try_next()? {
            for pageidx in pageset.iter() {
                let key = PageKey::new(idx.sid.clone(), pageidx);
                if let Some(page) = self.snapshot.get(&self.ks().pages, &key)? {
                    builder.write(&page);
                }
            }
        }
        Ok(builder.build())
    }

    pub fn find_missing_frames(
        &self,
        snapshot: &Snapshot,
    ) -> Result<Vec<SegmentRangeRef>, FjallStorageErr> {
        let mut missing_frames = vec![];
        let mut iter = self.iter_visible_pages(snapshot);
        while let Some((idx, pageset)) = iter.try_next()? {
            // find candidate frames (intersects with the visible pageset)
            let frames = idx.iter_frames(|pages| pageset.contains_any(pages));

            // A local segment has no frames. Its pages cannot be fetched
            // again, but an absent one is still missing.
            if idx.frames.is_empty() {
                let mut absent = Vec::new();
                for pageidx in pageset.iter() {
                    if !self
                        .snapshot
                        .contains_key(&self.ks().pages, &PageKey::new(idx.sid.clone(), pageidx))?
                    {
                        absent.push(pageidx.to_u32());
                    }
                }
                if !absent.is_empty() {
                    missing_frames.push(SegmentRangeRef {
                        sid: idx.sid.clone(),
                        bytes: 0..0,
                        pageset: PageSet::from(Splinter::from_iter(absent)),
                    });
                }
                continue;
            }

            // A frame is missing if any of its visible pages is absent. The
            // returned page set holds exactly the absent visible pages.
            for mut frame in frames {
                let mut absent = Vec::new();
                for pageidx in frame.pageset.iter() {
                    if pageset.contains(pageidx)
                        && !self.snapshot.contains_key(
                            &self.ks().pages,
                            &PageKey::new(frame.sid.clone(), pageidx),
                        )?
                    {
                        absent.push(pageidx.to_u32());
                    }
                }
                if !absent.is_empty() {
                    frame.pageset = PageSet::from(Splinter::from_iter(absent));
                    missing_frames.push(frame);
                }
            }
        }
        Ok(missing_frames)
    }
}

pub struct WriteBatch<'a> {
    ks: &'a Keyspaces,
    batch: OwnedWriteBatch,
}

impl<'a> WriteBatch<'a> {
    fn open(storage: &'a FjallStorage) -> Self {
        let ks = &storage.ks;
        let batch = storage.db.batch();
        Self { ks, batch }
    }

    pub fn write_tag(&mut self, tag: &str, vid: VolumeId) {
        self.batch.insert_typed(&self.ks.tags, tag.into(), vid);
    }

    pub fn write_commit(&mut self, commit: Commit) {
        self.store_commit(commit, false);
    }

    // Only split a binding checked at fetch, built for a successful push, or
    // rebound for a fork.
    fn store_commit(&mut self, mut commit: Commit, verified: bool) {
        // keep the checkpoint index up to date
        for &checkpoint in commit.checkpoints() {
            self.batch.insert_typed(
                &self.ks.checkpoints,
                LogRef::new(commit.log.clone(), checkpoint),
                (),
            );
        }

        let leaves = if verified {
            std::mem::take(&mut commit.leaf_hashes)
        } else {
            LeafHashIndex::default()
        };
        let indexed = !leaves.is_empty();
        let mut hashes = leaves.iter();
        // keep the page version index up to date
        if let Some(segment_idx) = commit.segment_idx() {
            for pageidx in segment_idx.pageset.iter() {
                self.batch.insert_typed(
                    &self.ks.page_versions,
                    PageVersion::new(commit.log.clone(), pageidx, commit.lsn),
                    if indexed {
                        let (index, hash) = hashes.next().expect("validated leaf index");
                        assert_eq!(index, pageidx, "validated leaf index");
                        PageLeaf { sid: Some(segment_idx.sid.clone()), hash }
                    } else {
                        PageLeaf::default()
                    },
                );
            }
        }

        self.batch.insert_typed(
            &self.ks.log,
            commit.logref(),
            StoredCommit { header: commit, verified },
        );
    }

    pub fn write_volume(&mut self, volume: Volume) {
        self.batch
            .insert_typed(&self.ks.volumes, volume.vid.clone(), volume);
    }

    pub fn write_page(&mut self, sid: SegmentId, pageidx: PageIdx, page: Page) {
        self.batch
            .insert_typed(&self.ks.pages, PageKey::new(sid, pageidx), page);
    }

    pub fn commit(self) -> Result<(), FjallStorageErr> {
        Ok(self.batch.commit()?)
    }
}

pub struct ReadWriteGuard<'a> {
    _permit: MutexGuard<'a, ()>,
    read: ReadGuard<'a>,
}

impl<'a> ReadWriteGuard<'a> {
    fn open(storage: &'a FjallStorage) -> Self {
        // TODO: consider adding some kind of deadlock detection
        let _permit = storage.lock.lock();
        // IMPORTANT: take the read snapshot after taking the lock
        let read = storage.read();
        Self { _permit, read }
    }

    fn ks(&self) -> &'a Keyspaces {
        self.read.ks()
    }

    pub fn tag_replace(
        self,
        tag: &str,
        vid: VolumeId,
    ) -> Result<Option<VolumeId>, FjallStorageErr> {
        let out = self.read.get_tag(tag)?;
        self.ks().tags.insert(tag.into(), vid)?;
        Ok(out)
    }

    /// Record a boundary on the volume's remote log, shared by its other volumes.
    pub fn set_leaf_hash_min_lsn(
        &self,
        vid: &VolumeId,
        min_lsn: LSN,
    ) -> Result<(), FjallStorageErr> {
        let log = self.read.volume(vid)?.remote;
        let mut batch = self.read.storage.batch();
        self.stage_log_boundary(&mut batch, &log, Some(min_lsn))?;
        batch.commit()
    }

    fn stage_log_boundary(
        &self,
        batch: &mut WriteBatch<'_>,
        log: &LogId,
        observed: Option<LSN>,
    ) -> Result<Option<LSN>, FjallStorageErr> {
        let record = self.read.snapshot.get(&self.ks().log_integrity, log)?;
        let previous = match &record {
            Some(record) => record.leaf_hash_min_lsn,
            None => self.read.legacy_log_boundary(log)?,
        };
        let boundary = previous.into_iter().chain(observed).min();
        if record.is_none() || previous != boundary {
            batch.batch.insert_typed(
                &self.ks().log_integrity,
                log.clone(),
                LogIntegrity { leaf_hash_min_lsn: boundary },
            );
        }
        Ok(boundary)
    }

    /// Records the boundary shown by the leading commits of a fetch that
    /// failed before it could be stored. Stops at the first commit that does
    /// not check out. Stores no commits.
    pub(crate) fn record_verified_boundary(
        &self,
        log: &LogId,
        commits: &[Commit],
        required_from: Option<LSN>,
    ) -> Result<(), FjallStorageErr> {
        let mut batch = self.read.storage.batch();
        let boundary = self.stage_log_boundary(&mut batch, log, None)?;
        let required_from = boundary.into_iter().chain(required_from).min();
        let mut verified_from: Option<LSN> = None;
        for commit in commits {
            let existing = self.read.get_commit(log, commit.lsn)?;
            if existing.as_ref().is_some_and(|stored| stored != commit)
                || commit.verify_leaf_index(required_from).is_err()
            {
                break;
            }
            if commit.establishes_leaf_hash_boundary() {
                verified_from = verified_from.into_iter().chain([commit.lsn]).min();
            }
        }
        if verified_from.is_some() {
            let mut batch = self.read.storage.batch();
            self.stage_log_boundary(&mut batch, log, verified_from)?;
            batch.commit()?;
        }
        Ok(())
    }

    pub(crate) fn store_fetched_commits(
        &self,
        log: &LogId,
        commits: Vec<Commit>,
        required_from: Option<LSN>,
    ) -> Result<(), FjallStorageErr> {
        let mut batch = self.read.storage.batch();
        let observed = commits
            .iter()
            .filter(|c| c.establishes_leaf_hash_boundary())
            .map(|c| c.lsn)
            .min();
        let boundary = self.stage_log_boundary(&mut batch, log, observed)?;
        let required_from = boundary.into_iter().chain(required_from).min();
        // The earliest commit in this fetch whose Merkle binding verified.
        let mut verified_from: Option<LSN> = None;
        let store = |batch: &mut WriteBatch<'_>| -> Result<(), FjallStorageErr> {
            for commit in commits {
                let existing = self.read.get_commit(log, commit.lsn)?;
                // Checkpoints are marked at creation. There is no production
                // operation that rewrites an existing commit, even its segment ID.
                if existing.as_ref().is_some_and(|stored| stored != &commit) {
                    return Err(LogicalErr::StoredCommitMismatch { commit: commit.logref() }.into());
                }
                commit.verify_leaf_index(required_from)?;
                if commit.establishes_leaf_hash_boundary() {
                    verified_from = verified_from.into_iter().chain([commit.lsn]).min();
                }
                if existing.is_none() {
                    let verified = commit.establishes_leaf_hash_boundary()
                        || required_from.is_some_and(|min| commit.lsn >= min);
                    batch.store_commit(commit, verified);
                }
            }
            Ok(())
        };
        match store(&mut batch) {
            Ok(()) => batch.commit(),
            Err(err) => {
                // The fetch is rejected as a whole, but a binding that
                // verified has been observed. Keep that boundary so a later
                // fetch cannot accept a commit without one at that LSN.
                if verified_from.is_some() {
                    let mut batch = self.read.storage.batch();
                    self.stage_log_boundary(&mut batch, log, verified_from)?;
                    batch.commit()?;
                }
                Err(err)
            }
        }
    }

    /// opens a volume. if any id is missing, it will be randomly
    /// generated. If the volume already exists, this function will fail if its
    /// remote Log doesn't match.
    pub fn volume_open(
        self,
        vid: Option<VolumeId>,
        local: Option<LogId>,
        remote: Option<LogId>,
    ) -> Result<Volume, FjallStorageErr> {
        // generate the VolumeId if it's not specified
        let vid = vid.unwrap_or_else(VolumeId::random);

        // lookup the volume if specified
        if let Some(volume) = self.read.snapshot.get(&self.ks().volumes, &vid)? {
            if let Some(remote) = remote
                && volume.remote != remote
            {
                return Err(LogicalErr::VolumeRemoteMismatch {
                    vid: volume.vid,
                    expected: remote,
                    actual: volume.remote,
                }
                .into());
            }
            return self.read.with_log_boundary(volume);
        }

        // determine the local and remote LogIds
        let local = local.unwrap_or_else(LogId::random);
        let remote = remote.unwrap_or_else(LogId::random);

        // if the remote exists, set the sync point to start from the latest
        // remote lsn
        let sync = self
            .read
            .latest_lsn(&remote)?
            .map(|latest_remote| SyncPoint {
                remote: latest_remote,
                local_watermark: None,
            });

        // create the new volume
        let volume = Volume::new(vid.clone(), local, remote, sync, None);
        self.ks().volumes.insert(vid, volume.clone())?;

        tracing::debug!(
            vid = ?volume.vid,
            local_log = ?volume.local,
            remote_log = ?volume.remote,
            "open volume"
        );

        self.read.with_log_boundary(volume)
    }

    /// Attempt to execute a local commit to the specified Volume's local Log.
    ///
    /// Returns the resulting `Snapshot` on success
    pub fn commit(
        self,
        vid: &VolumeId,
        snapshot: Snapshot,
        page_count: PageCount,
        pages: BTreeMap<PageIdx, Page>,
    ) -> Result<Snapshot, FjallStorageErr> {
        // Verify that the commit was constructed using the latest snapshot for
        // the volume.
        if !self.read.is_latest_snapshot(vid, &snapshot)? {
            return Err(LogicalErr::VolumeConcurrentWrite(vid.clone()).into());
        }

        let volume = self.read.volume(vid)?;

        // the commit_lsn is the next lsn for the volume's local Log
        let commit_lsn = self
            .read
            .latest_lsn(&volume.local)?
            .map_or(LSN::FIRST, |lsn| lsn.next());

        let maybe_checkpoint = if page_count.to_usize() == pages.len() {
            thin_vec![commit_lsn]
        } else {
            thin_vec![]
        };

        tracing::debug!(vid=?volume.vid, log=?volume.local, %commit_lsn, "local commit");

        // build the segment index
        let pageset = PageSet::from(Splinter::from_iter(pages.keys().map(|&k| k.to_u32())));
        let sid = SegmentId::random();
        let segment = SegmentIdx::new(sid.clone(), pageset);

        // build the commit
        let commit = Commit::new(volume.local.clone(), commit_lsn, page_count)
            .with_checkpoints(maybe_checkpoint)
            .with_segment_idx(Some(segment));

        // write out the segment and commit to storage
        let mut batch = self.read.storage.batch();
        for (pageidx, page) in pages {
            batch.write_page(sid.clone(), pageidx, page);
        }
        batch.write_commit(commit);
        batch.commit()?;

        // open a new ReadGuard to read an updated snapshot
        // since we are holding a read_write lock, we know that no other thread
        // is concurrently committing to the volume, so we know this snapshot
        // will reflect the commit we just executed
        self.read.storage.read().snapshot(&volume.vid)
    }

    /// Verify we are ready to make a remote commit and update the volume
    /// with a `PendingCommit`
    pub fn remote_commit_prepare(
        self,
        vid: &VolumeId,
        local: &LogId,
        remote: &LogId,
        pending_commit: PendingCommit,
    ) -> Result<(), FjallStorageErr> {
        let volume = self.read.volume(vid)?;

        // The volume may have been deleted and reopened with other logs
        // while this push was planning.
        if &volume.local != local || &volume.remote != remote {
            return Err(LogicalErr::VolumeConcurrentWrite(volume.vid).into());
        }

        assert!(
            volume.pending_commit().is_none(),
            "BUG: pending commit is present"
        );

        // ensure LSN monotonicity
        if let Some(local_watermark) = volume.local_watermark() {
            assert!(
                local_watermark < pending_commit.local,
                "BUG: local_watermark monotonicity violation"
            );
        }
        // Another volume on the same remote log may have fetched a newer
        // commit while this push was planning. The plan is stale; the next
        // attempt will see the new state.
        let latest_remote = self.read.latest_lsn(&volume.remote)?;
        if latest_remote != pending_commit.commit.checked_prev() {
            return Err(LogicalErr::VolumeConcurrentWrite(volume.vid).into());
        }

        // remember to set the commit hash
        assert!(pending_commit.commit_hash != CommitHash::ZERO);

        // save the new pending commit
        let volume = volume.with_pending_commit(Some(pending_commit));
        self.ks().volumes.insert(volume.vid.clone(), volume)?;

        Ok(())
    }

    /// Finish the remote commit process by writing out an updated volume
    /// and recording the remote commit locally
    pub fn remote_commit_success(
        &self,
        vid: &VolumeId,
        remote_commit: Commit,
    ) -> Result<(), FjallStorageErr> {
        let volume = self.read.volume(vid)?;

        // verify the pending commit matches the remote commit
        if volume.remote != remote_commit.log {
            return Err(LogicalErr::VolumeConcurrentWrite(volume.vid).into());
        }
        // Completion applies only to the exact operation that was prepared.
        let pending_commit = volume
            .pending_commit
            .clone()
            .filter(|pending| {
                pending.commit == remote_commit.lsn()
                    && Some(&pending.commit_hash) == remote_commit.commit_hash()
            })
            .ok_or_else(|| LogicalErr::VolumeConcurrentWrite(volume.vid.clone()))?;

        // if we already know about this remote commit (which can happen during
        // recovery), verify that the commit we have is the same as the remote
        let existing = self
            .read
            .get_commit(&remote_commit.log, remote_commit.lsn)?;
        if existing
            .as_ref()
            .is_some_and(|stored| stored != &remote_commit)
        {
            return Err(LogicalErr::StoredCommitMismatch { commit: remote_commit.logref() }.into());
        }

        // update the volume with the new sync points and no pending_commit
        let volume = Volume {
            sync: Some(pending_commit.into()),
            pending_commit: None,
            ..volume
        };

        let mut batch = self.read.storage.batch();
        // This writer only pushes commits with a Merkle binding, so its own
        // push establishes the boundary whatever the fetched copy claims.
        self.stage_log_boundary(&mut batch, &remote_commit.log, Some(remote_commit.lsn))?;
        if existing.is_none() {
            // The push path built the index and commitment together.
            batch.store_commit(remote_commit, true);
        }
        batch.write_volume(volume);
        batch.commit()?;

        Ok(())
    }

    /// Drop a pending commit without applying it. This should only be called
    /// after receiving a rejection from the remote.
    pub fn drop_pending_commit(&self, vid: &VolumeId) -> Result<(), FjallStorageErr> {
        let volume = self.read.volume(vid)?;
        self.ks()
            .volumes
            .insert(volume.vid.clone(), volume.with_pending_commit(None))
    }

    /// Attempt to recover a pending commit by checking to see if it's included in the remote log.
    /// There are three outcomes:
    /// 1. the remote log contains a commit with the pending LSN and commit hash -> `remote_commit_success`
    /// 2. the remote log contains a commit with the pending LSN and different commit hash -> `drop_pending_commit`
    /// 3. the remote log doesn't contain a commit with the pending LSN -> `drop_pending_commit`
    ///
    /// Notably, this function ALWAYS drops the pending commit. So make sure you fetch the log before calling this function
    pub fn recover_pending_commit(self, vid: &VolumeId) -> Result<(), FjallStorageErr> {
        let volume = self.read.volume(vid)?;
        if let Some(pending) = volume.pending_commit {
            tracing::debug!(?pending, "attempting to recover pending commit");

            match self.read.get_commit(&volume.remote, pending.commit)? {
                // This writer only pushes commits with a Merkle binding, so
                // the hash alone is not enough: a commit carrying our hash
                // without a valid binding is not the commit we prepared.
                Some(commit)
                    if commit.commit_hash() == Some(&pending.commit_hash)
                        && commit.verify_leaf_index(Some(commit.lsn)).is_ok() =>
                {
                    // case 1: remote contains the commit
                    #[cfg(feature = "precept")]
                    precept::expect_reachable!("recover pending commit: success", { "vid": vid });
                    self.remote_commit_success(&volume.vid, commit)?;
                    tracing::debug!("recovery success");
                    Ok(())
                }
                Some(commit) => {
                    // Case 2: remote contains a different commit
                    #[cfg(feature = "precept")]
                    precept::expect_reachable!("recover pending commit: diverged", { "vid": vid });
                    self.drop_pending_commit(&volume.vid)?;
                    tracing::warn!(
                        "pending commit recovery failed for volume {}, commit {}/{} already exists with different hash: {:?}",
                        volume.vid,
                        volume.remote,
                        pending.commit,
                        commit.commit_hash
                    );
                    Err(LogicalErr::VolumeDiverged(volume.vid).into())
                }
                None => {
                    // Case 3: remote doesn't contain the commit
                    #[cfg(feature = "precept")]
                    precept::expect_reachable!("recover pending commit: push failed", { "vid": vid });
                    self.drop_pending_commit(&volume.vid)?;
                    tracing::debug!(
                        "recovered from failed push; dropped uncommitted pending commit"
                    );
                    Ok(())
                }
            }
        } else {
            // recovery not needed
            Ok(())
        }
    }

    pub fn sync_remote_to_local(self, vid: VolumeId) -> Result<(), FjallStorageErr> {
        let volume = self.read.volume(&vid)?;

        // check to see if we have any changes to sync
        let latest_remote = self.read.latest_lsn(&volume.remote)?;
        let Some(remote_changes) = volume.remote_changes(latest_remote) else {
            // nothing to sync
            return Ok(());
        };

        // check for divergence
        let latest_local = self.read.latest_lsn(&volume.local)?;
        if volume.local_changes(latest_local).is_some() {
            // the remote and local logs have diverged
            let status = volume.status(latest_local, latest_remote);
            tracing::debug!("volume {} has diverged; status=`{status}`", volume.vid);
            return Err(LogicalErr::VolumeDiverged(volume.vid).into());
        }

        tracing::debug!(
            vid = ?volume.vid,
            sync = ?volume.sync(),
            lsns = %remote_changes.to_string(),
            local = ?volume.local,
            remote = ?volume.remote,
            "fast-forwarding volume"
        );

        // to perform the sync, we simply need to update the volume's SyncPoint
        // to reference the latest remote_lsn
        let remote_lsn = *remote_changes.end();

        let new_sync = match volume.sync() {
            Some(sync) => {
                assert!(
                    remote_lsn > sync.remote,
                    "BUG: attempt to sync volume to older version of the remote"
                );
                SyncPoint {
                    remote: remote_lsn,
                    local_watermark: sync.local_watermark,
                }
            }
            None => SyncPoint {
                remote: remote_lsn,
                local_watermark: None,
            },
        };

        // update the sync point
        self.ks()
            .volumes
            .insert(volume.vid.clone(), volume.with_sync(Some(new_sync)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsn;

    #[test]
    fn read_existing_inline_index_after_reopen() {
        use crate::{
            core::CommitHashBuilder, remote::RemoteConfig, rt::runtime::Runtime,
            volume_reader::VolumeRead,
        };
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let log = LogId::random();
        let sid = SegmentId::random();
        let pageidx = PageIdx::FIRST;
        let page = Page::test_filled(77);
        let count = pageidx.pages();
        let mut builder = CommitHashBuilder::new(log.clone(), LSN::FIRST, count, count);
        builder.write_page(pageidx, &page);
        let (hash, leaves) = builder.build_with_leaf_hashes();
        let commit = Commit::new(log.clone(), LSN::FIRST, count)
            .with_segment_idx(Some(SegmentIdx::new(
                sid.clone(),
                PageSet::from_range(pageidx..=pageidx),
            )))
            .with_commit_hash(Some(hash))
            .with_leaf_hashes(leaves);
        {
            // Use the exact key/value types of the old store, bypassing the new writer.
            let db = Database::builder(dir.path()).open().unwrap();
            let commits = TypedKeyspace::open(&db, "log", Default::default).unwrap();
            commits.insert(commit.logref(), commit.clone()).unwrap();
            let versions = TypedKeyspace::open(&db, "page_versions", Default::default).unwrap();
            versions
                .insert(PageVersion::new(log.clone(), pageidx, LSN::FIRST), ())
                .unwrap();
            let pages = TypedKeyspace::open(&db, "pages", Default::default).unwrap();
            pages
                .insert(PageKey::new(sid.clone(), pageidx), page.clone())
                .unwrap();
        }
        let storage = Arc::new(FjallStorage::open(dir.path()).unwrap());
        let tokio = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let runtime = Runtime::new(
            tokio.handle().clone(),
            Arc::new(RemoteConfig::Memory.build().unwrap()),
            storage.clone(),
            None,
            true,
        );
        let vol = runtime.volume_open(None, None, Some(log.clone())).unwrap();
        let reader = runtime.volume_reader(vol.vid).unwrap();
        assert_eq!(runtime.get_commit(&log, LSN::FIRST).unwrap(), Some(commit));
        assert_eq!(reader.read_page(pageidx).unwrap(), page);
        runtime.snapshot_hydrate(reader.snapshot().clone()).unwrap();
        runtime
            .verify_snapshot_commit_hashes(reader.snapshot())
            .unwrap();
        storage
            .write_page(sid, pageidx, Page::test_filled(78))
            .unwrap();
        assert!(matches!(
            reader.read_page(pageidx),
            Err(crate::GraftErr::Logical(LogicalErr::PageIntegrity { .. }))
        ));
    }

    #[test]
    fn hydrate_trusts_fetched_binding_but_audit_rechecks_it() {
        use crate::{core::CommitHashBuilder, remote::RemoteConfig, rt::runtime::Runtime};
        use std::sync::Arc;

        let storage = Arc::new(FjallStorage::open_temporary().unwrap());
        let log = LogId::random();
        let sid = SegmentId::random();
        let p = PageIdx::FIRST;
        let page = Page::test_filled(41);
        let mut builder = CommitHashBuilder::new(log.clone(), LSN::FIRST, p.pages(), p.pages());
        builder.write_page(p, &page);
        let (hash, leaves) = builder.build_with_leaf_hashes();
        let commit = Commit::new(log.clone(), LSN::FIRST, p.pages())
            .with_segment_idx(Some(SegmentIdx::new(
                sid.clone(),
                PageSet::from_range(p..=p),
            )))
            .with_commit_hash(Some(hash))
            .with_leaf_hashes(leaves);
        storage
            .read_write()
            .store_fetched_commits(&log, vec![commit.clone()], None)
            .unwrap();
        assert_eq!(
            storage
                .read()
                .get_commit(&log, LSN::FIRST)
                .unwrap()
                .unwrap(),
            commit
        );
        storage.write_page(sid, p, page).unwrap();
        let key = commit.logref();
        let mut stored = storage.read().commit_header(&key).unwrap();
        assert!(stored.verified && stored.header.leaf_hashes.is_empty());
        stored.header.commit_hash = Some(CommitHash::ZERO);
        storage.ks.log.insert(key, stored).unwrap();

        let tokio = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let runtime = Runtime::new(
            tokio.handle().clone(),
            Arc::new(RemoteConfig::Memory.build().unwrap()),
            storage.clone(),
            None,
            false,
        );
        let snapshot = Snapshot::new(log.clone(), LSN::FIRST..=LSN::FIRST, p.pages());
        runtime.snapshot_hydrate(snapshot.clone()).unwrap();
        assert!(matches!(
            runtime.verify_snapshot_commit_hashes(&snapshot),
            Err(crate::GraftErr::Logical(
                LogicalErr::CommitHashMismatch { .. }
            ))
        ));
        // An old-style empty row beneath a verified header must fail closed.
        storage
            .ks
            .page_versions
            .insert(PageVersion::new(log, p, LSN::FIRST), PageLeaf::default())
            .unwrap();
        assert!(matches!(
            runtime.read_page(&snapshot, p),
            Err(crate::GraftErr::Logical(LogicalErr::MissingLeafHash { .. }))
        ));
    }

    #[test]
    fn read_persists_absent_legacy_boundary() -> Result<(), FjallStorageErr> {
        use crate::{remote::RemoteConfig, rt::runtime::Runtime};
        use std::sync::Arc;

        let storage = Arc::new(FjallStorage::open_temporary()?);
        let log = LogId::random();
        let tokio = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let runtime = Runtime::new(
            tokio.handle().clone(),
            Arc::new(RemoteConfig::Memory.build().unwrap()),
            storage.clone(),
            None,
            false,
        );
        let volume = runtime.volume_open(None, None, Some(log.clone())).unwrap();
        let read = storage.read();
        assert_eq!(read.log_boundary(&log)?, None);
        // Even the absence of a boundary is durable. Poison a historical
        // value so a repeated scan (including on a no-op fetch) would fail.
        let raw = storage.db.keyspace("log", Default::default)?;
        use super::fjall_repr::FjallReprRef;
        raw.insert(LogRef::new(log.clone(), LSN::FIRST).into_slice(), [0xff])?;
        assert_eq!(read.log_boundary(&log)?, None);
        assert_eq!(storage.read().log_boundary(&log)?, None);
        runtime.volume_pull(volume.vid).unwrap();
        Ok(())
    }

    #[test]
    fn migrate_old_volume_and_commit_boundaries() -> Result<(), FjallStorageErr> {
        let dir = tempfile::tempdir()?;
        let volume_log = LogId::random();
        let commit_log = LogId::random();
        let legacy_log = LogId::random();
        {
            // Seed the old schema, including a log fetched without a volume.
            let db = Database::builder(dir.path()).open()?;
            let volumes = TypedKeyspace::open(&db, "volumes", Default::default)?;
            for min in [lsn!(5), lsn!(2)] {
                let mut volume = Volume::new_random();
                volume.remote = volume_log.clone();
                volume.leaf_hash_min_lsn = Some(min);
                volumes.insert(volume.vid.clone(), volume)?;
            }
            let log = TypedKeyspace::open(&db, "log", Default::default)?;
            for (id, flagged) in [(commit_log.clone(), true), (legacy_log.clone(), false)] {
                let hash = crate::core::CommitHashBuilder::new(
                    id.clone(),
                    LSN::FIRST,
                    PageCount::ZERO,
                    PageCount::ZERO,
                )
                .build();
                let commit = Commit::new(id, LSN::FIRST, PageCount::ZERO)
                    .with_commit_hash(Some(hash))
                    .with_leaf_hashes_required(flagged);
                log.insert(commit.logref(), commit)?;
            }
        }
        let storage = FjallStorage::open(dir.path())?;
        for (log, expected) in [
            (volume_log, Some(lsn!(2))),
            (commit_log, Some(LSN::FIRST)),
            (legacy_log, None),
        ] {
            storage
                .read_write()
                .store_fetched_commits(&log, vec![], None)?;
            let volume = storage.read_write().volume_open(None, None, Some(log))?;
            assert_eq!(volume.leaf_hash_min_lsn, expected);
        }
        Ok(())
    }
}
