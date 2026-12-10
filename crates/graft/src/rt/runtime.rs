use std::{sync::Arc, time::Duration};

use crate::core::{
    LogId, PageCount, PageIdx, VolumeId, checksum::Checksum, commit::Commit, logref::LogRef,
    lsn::LSN, page::Page, pageset::PageSet,
};
use bytestring::ByteString;
use tracing::Instrument;
use tryiter::TryIteratorExt;

use crate::{
    GraftErr, LogicalErr,
    remote::Remote,
    rt::{
        action::{Action, FetchLog, FetchSegment, HydrateSnapshot, RemoteCommit},
        task::{autosync::AutosyncTask, supervise},
    },
    snapshot::Snapshot,
    volume::{Volume, VolumeStatus},
    volume_reader::VolumeReader,
    volume_writer::VolumeWriter,
};

use crate::local::fjall_storage::FjallStorage;

type Result<T> = std::result::Result<T, GraftErr>;

#[derive(Clone, Debug)]
pub struct Runtime {
    inner: Arc<RuntimeInner>,
}

#[derive(Debug)]
struct RuntimeInner {
    tokio: tokio::runtime::Handle,
    storage: Arc<FjallStorage>,
    remote: Arc<Remote>,
    require_leaf_hashes: bool,
}

impl Runtime {
    /// Create a Graft `Runtime` wrapping the provided Tokio runtime handle.
    pub fn new(
        tokio_rt: tokio::runtime::Handle,
        remote: Arc<Remote>,
        storage: Arc<FjallStorage>,
        autosync: Option<Duration>,
        require_leaf_hashes: bool,
    ) -> Runtime {
        // spin up background tasks as needed
        if let Some(interval) = autosync {
            let _guard = tokio_rt.enter();
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            tokio_rt.spawn(supervise(
                storage.clone(),
                remote.clone(),
                AutosyncTask::new(ticker, require_leaf_hashes),
            ));
        }
        Runtime {
            inner: Arc::new(RuntimeInner {
                tokio: tokio_rt,
                storage,
                remote,
                require_leaf_hashes,
            }),
        }
    }

    pub(crate) fn storage(&self) -> &FjallStorage {
        &self.inner.storage
    }

    /// Test-only: expose storage for page corruption tests.
    #[cfg(feature = "testutil")]
    pub fn storage_for_test(&self) -> &FjallStorage {
        &self.inner.storage
    }

    pub(crate) fn read_page(&self, snapshot: &Snapshot, pageidx: PageIdx) -> Result<Page> {
        let reader = self.storage().read();
        let Some((key, leaf)) = reader.search_page_version(snapshot, pageidx)? else {
            return Ok(Page::EMPTY);
        };
        if let Some(sid) = &leaf.sid
            && let Some(page) = reader.read_page(sid.clone(), pageidx)?
        {
            crate::core::LeafHashIndex::verify_hash(sid, pageidx, &page, leaf.hash)?;
            return Ok(page);
        }

        let stored = reader.commit_header(&key)?;
        let commit = &stored.header;
        let idx = commit
            .nonempty_segment()
            .ok_or(LogicalErr::InvalidMerkleCommit { commit: key })?;
        let hashes = stored.page_hashes();
        if !stored.verified {
            snapshot.check_required_leaf_hashes(commit, self.inner.require_leaf_hashes)?;
            if let Some(page) = reader.read_page(idx.sid.clone(), pageidx)? {
                hashes.verify_page(&reader, &idx.sid, pageidx, &page)?;
                return Ok(page);
            }
        } else if leaf.sid.as_ref() != Some(&idx.sid) {
            return Err(LogicalErr::MissingLeafHash { sid: idx.sid.clone(), pageidx }.into());
        }

        let range = idx
            .frame_for_pageidx(pageidx)
            .ok_or_else(|| LogicalErr::PageNotFound { sid: idx.sid.clone(), pageidx })?;
        self.run_action(FetchSegment { range, leaf_hashes: hashes.clone() })?;
        let reader = self.storage().read();
        let page = reader
            .read_page(idx.sid.clone(), pageidx)?
            .ok_or_else(|| LogicalErr::PageNotFound { sid: idx.sid.clone(), pageidx })?;
        hashes.verify_page(&reader, &idx.sid, pageidx, &page)?;
        Ok(page)
    }

    fn run_action<A: Action>(&self, action: A) -> Result<()> {
        let span = tracing::debug_span!("Action::run", ?action);

        self.inner.tokio.block_on(
            action
                .run(self.inner.storage.clone(), self.inner.remote.clone())
                .instrument(span),
        )
    }
}

// tag methods
impl Runtime {
    pub fn tag_iter(&self) -> impl Iterator<Item = Result<(ByteString, VolumeId)>> {
        self.storage().read().iter_tags().map_err(GraftErr::from)
    }

    pub fn tag_exists(&self, name: &str) -> Result<bool> {
        Ok(self.storage().read().tag_exists(name)?)
    }

    pub fn tag_get(&self, tag: &str) -> Result<Option<VolumeId>> {
        Ok(self.storage().read().get_tag(tag)?)
    }

    /// retrieves the `VolumeId` for a tag, replacing it with the provided `VolumeId`
    pub fn tag_replace(&self, tag: &str, vid: VolumeId) -> Result<Option<VolumeId>> {
        Ok(self.storage().read_write().tag_replace(tag, vid)?)
    }

    pub fn tag_delete(&self, tag: &str) -> Result<()> {
        Ok(self.storage().tag_delete(tag)?)
    }
}

// volume methods
impl Runtime {
    pub fn volume_iter(&self) -> impl Iterator<Item = Result<Volume>> {
        let reader = self.storage().read();
        reader
            .iter_volumes()
            .map(move |volume| Ok(reader.with_log_boundary(volume?)?))
    }

    pub fn volume_exists(&self, vid: &VolumeId) -> Result<bool> {
        Ok(self.storage().read().volume_exists(vid)?)
    }

    /// opens a volume. if any id is missing, it will be randomly
    /// generated. If the volume already exists, this function will fail if its
    /// remote Log doesn't match.
    pub fn volume_open(
        &self,
        vid: Option<VolumeId>,
        local: Option<LogId>,
        remote: Option<LogId>,
    ) -> Result<Volume> {
        Ok(self
            .storage()
            .read_write()
            .volume_open(vid, local, remote)?)
    }

    /// creates a new volume by forking an existing logref
    pub fn volume_from_logref(&self, logref: LogRef) -> Result<Option<Volume>> {
        Ok(self.storage().volume_from_logref(logref)?)
    }

    /// creates a new volume by forking an existing snapshot
    pub fn volume_from_snapshot(&self, snapshot: &Snapshot) -> Result<Volume> {
        Ok(self.storage().volume_from_snapshot(snapshot)?)
    }

    /// retrieves an existing volume. returns `LogicalErr::VolumeNotFound` if missing
    pub fn volume_get(&self, vid: &VolumeId) -> Result<Volume> {
        let reader = self.storage().read();
        Ok(reader.with_log_boundary(reader.volume(vid)?)?)
    }

    /// removes a volume but leaves the underlying logs in place
    pub fn volume_delete(&self, vid: &VolumeId) -> Result<()> {
        Ok(self.storage().volume_delete(vid)?)
    }

    /// fetches the latest changes to the remote and then pulls them into the volume
    pub fn volume_pull(&self, vid: VolumeId) -> Result<()> {
        let volume = self.inner.storage.read().volume(&vid)?;
        self.fetch_log(volume.remote.clone(), None, None)?;

        if volume.pending_commit.is_some() {
            self.storage().read_write().recover_pending_commit(&vid)?;
        }
        Ok(self
            .storage()
            .read_write()
            .sync_remote_to_local(volume.vid)?)
    }

    pub fn volume_push(&self, vid: VolumeId) -> Result<()> {
        self.run_action(RemoteCommit {
            vid,
            require_leaf_hashes: self.inner.require_leaf_hashes,
        })
    }

    pub fn volume_status(&self, vid: &VolumeId) -> Result<VolumeStatus> {
        let reader = self.storage().read();
        let volume = reader.volume(vid)?;
        let latest_local = reader.latest_lsn(&volume.local)?;
        let latest_remote = reader.latest_lsn(&volume.remote)?;
        Ok(volume.status(latest_local, latest_remote))
    }

    pub fn volume_snapshot(&self, vid: &VolumeId) -> Result<Snapshot> {
        Ok(self.storage().read().snapshot(vid)?)
    }

    pub fn volume_reader(&self, vid: VolumeId) -> Result<VolumeReader> {
        let snapshot = self.volume_snapshot(&vid)?;
        Ok(VolumeReader::new(self.clone(), vid, snapshot))
    }

    pub fn volume_writer(&self, vid: VolumeId) -> Result<VolumeWriter> {
        let snapshot = self.volume_snapshot(&vid)?;
        Ok(VolumeWriter::new(self.clone(), vid, snapshot))
    }
}

// log methods
impl Runtime {
    pub fn fetch_log(
        &self,
        log: LogId,
        max_lsn: Option<LSN>,
        leaf_hash_min_lsn: Option<LSN>,
    ) -> Result<()> {
        let effective_min = if self.inner.require_leaf_hashes {
            Some(LSN::FIRST)
        } else {
            leaf_hash_min_lsn
        };
        self.run_action(FetchLog {
            log,
            max_lsn,
            leaf_hash_min_lsn: effective_min,
        })
    }

    pub fn get_commit(&self, log: &LogId, lsn: LSN) -> Result<Option<Commit>> {
        Ok(self.storage().read().get_commit(log, lsn)?)
    }
}

// snapshot methods
impl Runtime {
    /// returns the total number of pages in the snapshot
    pub fn snapshot_pages(&self, snapshot: &Snapshot) -> Result<PageCount> {
        if let Some((log, lsn)) = snapshot.head() {
            Ok(self
                .storage()
                .read()
                .page_count(log, lsn)?
                .expect("BUG: missing head commit for snapshot"))
        } else {
            Ok(PageCount::ZERO)
        }
    }

    pub fn snapshot_is_latest(&self, vid: &VolumeId, snapshot: &Snapshot) -> Result<bool> {
        Ok(self.storage().read().is_latest_snapshot(vid, snapshot)?)
    }

    /// returns the checksum of the snapshot
    pub fn snapshot_checksum(&self, snapshot: &Snapshot) -> Result<Checksum> {
        Ok(self.storage().read().checksum(snapshot)?)
    }

    pub fn snapshot_missing_pages(&self, snapshot: &Snapshot) -> Result<PageSet> {
        let missing_frames = self.storage().read().find_missing_frames(snapshot)?;
        // merge missing_frames into a single PageSet
        Ok(missing_frames
            .into_iter()
            .fold(PageSet::EMPTY, |mut pageset, frame| {
                pageset |= frame.pageset;
                pageset
            }))
    }

    pub fn snapshot_hydrate(&self, snapshot: Snapshot) -> Result<()> {
        self.run_action(HydrateSnapshot {
            snapshot,
            require_leaf_hashes: self.inner.require_leaf_hashes,
        })
    }

    /// Verify commit bindings and the leaf hashes of visible cached pages.
    pub fn verify_snapshot_commit_hashes(&self, snapshot: &Snapshot) -> Result<()> {
        let reader = self.storage().read();
        let mut remaining = snapshot
            .page_count
            .last_pageidx()
            .map(|last| PageSet::from_range(PageIdx::FIRST..=last))
            .unwrap_or_default();
        for commit in reader.commits(snapshot) {
            let commit = commit?;
            let Some(idx) = commit.nonempty_segment() else {
                // Local forks can assign a new log/LSN to a page-count-only commit.
                if snapshot.is_local_log(&commit.log) && commit.leaf_hashes.is_empty() {
                    continue;
                }
                let min_lsn = if self.inner.require_leaf_hashes {
                    Some(LSN::FIRST)
                } else {
                    reader.log_boundary(&commit.log)?
                };
                commit.verify_leaf_index(min_lsn)?;
                continue;
            };
            commit.verify_leaf_index(None)?;
            let visible = remaining.cut(&idx.pageset);
            if commit.leaf_hashes.is_empty() {
                continue;
            }
            for pageidx in visible.iter() {
                let page = reader
                    .read_page(idx.sid.clone(), pageidx)?
                    .ok_or_else(|| LogicalErr::PageNotFound { sid: idx.sid.clone(), pageidx })?;
                commit.leaf_hashes.verify_page(&idx.sid, pageidx, &page)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use crate::core::{LogId, PageIdx, page::Page};
    use test_log::test;
    use tokio::time::sleep;

    use crate::{
        local::fjall_storage::FjallStorage, remote::RemoteConfig, rt::runtime::Runtime,
        volume_reader::VolumeRead, volume_writer::VolumeWrite,
    };

    #[test]
    fn runtime_sanity() {
        let tokio_rt = tokio::runtime::Builder::new_current_thread()
            .start_paused(true)
            .enable_all()
            .build()
            .unwrap();

        let remote = Arc::new(RemoteConfig::Memory.build().unwrap());
        let storage = Arc::new(FjallStorage::open_temporary().unwrap());
        let runtime = Runtime::new(
            tokio_rt.handle().clone(),
            remote.clone(),
            storage,
            Some(Duration::from_secs(1)),
            false,
        );

        let remote_log = LogId::random();
        let vid = runtime
            .volume_open(None, None, Some(remote_log.clone()))
            .unwrap()
            .vid;

        assert_eq!(runtime.volume_status(&vid).unwrap().to_string(), "_ r_",);

        // sanity check volume writer semantics
        let mut writer = runtime.volume_writer(vid.clone()).unwrap();
        for i in [1u8, 2, 5, 9] {
            let pageidx = PageIdx::must_new(i as u32);
            let page = Page::test_filled(i);
            writer.write_page(pageidx, page.clone()).unwrap();
            assert_eq!(writer.read_page(pageidx).unwrap(), page);
        }
        writer.commit().unwrap();

        assert_eq!(runtime.volume_status(&vid).unwrap().to_string(), "+1 r_",);

        // sanity check volume reader semantics
        let reader = runtime.volume_reader(vid.clone()).unwrap();
        tracing::info!("got snapshot {:?}", reader.snapshot());
        for i in [1u8, 2, 5, 9] {
            let pageidx = PageIdx::must_new(i as u32);
            let page = Page::test_filled(i);
            assert!(
                reader.read_page(pageidx).unwrap().into_bytes() == page.into_bytes(),
                "pages aren't equal"
            );
        }

        // create a second runtime connected to the same remote
        let storage = Arc::new(FjallStorage::open_temporary().unwrap());
        let runtime_2 = Runtime::new(
            tokio_rt.handle().clone(),
            remote.clone(),
            storage,
            Some(Duration::from_secs(1)),
            false,
        );

        // open the same remote log in the second runtime
        let vid_2 = runtime_2
            .volume_open(None, None, Some(remote_log))
            .unwrap()
            .vid;

        // let both runtimes run for a little while
        tokio_rt.block_on(async {
            // this sleep lets tokio advance time, allowing the runtime to flush all its jobs
            sleep(Duration::from_secs(5)).await;
            let tree = remote.testonly_format_tree().await;
            tracing::info!("remote tree\n{tree}")
        });

        assert_eq!(runtime.volume_status(&vid).unwrap().to_string(), "1 r1",);
        assert_eq!(runtime_2.volume_status(&vid_2).unwrap().to_string(), "_ r1",);

        // sanity check volume reader semantics in the second runtime
        let reader_2 = runtime_2.volume_reader(vid_2.clone()).unwrap();
        let task = tokio_rt.spawn_blocking(move || {
            for i in [1u8, 2, 5, 9] {
                let pageidx = PageIdx::must_new(i as u32);
                tracing::info!("checking page {pageidx}");
                let expected = Page::test_filled(i);
                let actual = reader_2.read_page(pageidx).unwrap();
                assert_eq!(expected, actual, "read unexpected page contents");
            }
        });
        tokio_rt.block_on(task).unwrap();

        // now write to the second volume, and sync back to the first
        let mut writer_2 = runtime_2.volume_writer(vid_2.clone()).unwrap();
        for i in [3u8, 4, 5, 7] {
            let pageidx = PageIdx::must_new(i as u32);
            let page = Page::test_filled(i + 10);
            writer_2.write_page(pageidx, page.clone()).unwrap();
            assert_eq!(writer_2.read_page(pageidx).unwrap(), page);
        }
        writer_2.commit().unwrap();

        // let both runtimes run for a little while
        tokio_rt.block_on(async {
            // this sleep lets tokio advance time, allowing the runtime to flush all its jobs
            sleep(Duration::from_secs(5)).await;
            let tree = remote.testonly_format_tree().await;
            tracing::info!("remote tree\n{tree}")
        });

        assert_eq!(runtime.volume_status(&vid).unwrap().to_string(), "1 r2",);
        assert_eq!(runtime_2.volume_status(&vid_2).unwrap().to_string(), "1 r2",);

        // sanity check volume reader semantics in the first runtime
        let reader = runtime.volume_reader(vid.clone()).unwrap();
        let task = tokio_rt.spawn_blocking(move || {
            for i in [3u8, 4, 5, 7] {
                let pageidx = PageIdx::must_new(i as u32);
                tracing::info!("checking page {pageidx}");
                let expected = Page::test_filled(i + 10);
                let actual = reader.read_page(pageidx).unwrap();
                assert_eq!(expected, actual, "read unexpected page contents");
            }
        });
        tokio_rt.block_on(task).unwrap();
    }

    /// Regression: a legacy commit (created before the leaf-hash feature) has an
    /// empty `LeafHashIndex` but carries a `commit_hash` computed by the old
    /// pre-Merkle scheme. `verify_snapshot_commit_hashes` must skip such commits
    /// rather than recompute them with the new Merkle builder, which would always
    /// mismatch and raise a false-positive `CommitHashMismatch` on legitimate
    /// upstream / pre-Merkle data.
    #[test]
    fn legacy_commit_skipped_in_hydrate_verification() {
        use crate::core::{CommitHashBuilder, PageCount, commit::LeafHashIndex};
        use crate::{lsn, pageidx};

        // Kept in scope so the tokio Handle handed to Runtime stays valid.
        let tokio_rt = tokio::runtime::Builder::new_current_thread()
            .start_paused(true)
            .enable_all()
            .build()
            .unwrap();

        let remote = Arc::new(RemoteConfig::Memory.build().unwrap());
        let storage = Arc::new(FjallStorage::open_temporary().unwrap());
        let runtime = Runtime::new(
            tokio_rt.handle().clone(),
            remote.clone(),
            storage.clone(),
            None,
            false,
        );

        // Produce a genuine commit and push it so it gains a segment index,
        // leaf hashes, and a Merkle-format commit hash.
        let log = LogId::random();
        let vid = runtime
            .volume_open(None, None, Some(log.clone()))
            .unwrap()
            .vid;
        let mut writer = runtime.volume_writer(vid.clone()).unwrap();
        writer
            .write_page(pageidx!(1), Page::test_filled(0xAA))
            .unwrap();
        writer
            .write_page(pageidx!(2), Page::test_filled(0xBB))
            .unwrap();
        writer.commit().unwrap();
        runtime.volume_push(vid.clone()).unwrap();

        let reader = runtime.volume_reader(vid.clone()).unwrap();
        let snapshot = reader.snapshot().clone();
        // Force pages local so the verification scan can read them back.
        reader.read_page(pageidx!(1)).unwrap();
        reader.read_page(pageidx!(2)).unwrap();

        // Control: the genuine (Merkle-format) commit verifies cleanly.
        runtime.verify_snapshot_commit_hashes(&snapshot).unwrap();

        // Find the genuine commit directly in the snapshot (avoids guessing its
        // log/LSN) and rewrite it in place as a legacy commit: drop the leaf
        // hashes and swap in a stale hash the Merkle builder would never produce.
        let genuine = {
            let read = storage.read();
            read.commits(&snapshot)
                .find_map(|c| {
                    let c = c.unwrap();
                    (!c.leaf_hashes.is_empty()
                        && c.commit_hash.is_some()
                        && c.segment_idx.is_some())
                    .then_some(c)
                })
                .expect("snapshot should contain a Merkle commit after push")
        };

        let stale_hash = CommitHashBuilder::new(
            log.clone(),
            lsn!(424242),
            genuine.page_count,
            PageCount::ZERO,
        )
        .build();
        assert_ne!(
            genuine.commit_hash.as_ref(),
            Some(&stale_hash),
            "stale hash must differ from the genuine commit hash"
        );

        let legacy = genuine
            .with_leaf_hashes(LeafHashIndex::default())
            .with_leaf_hashes_required(false)
            .with_commit_hash(Some(stale_hash));

        let mut batch = storage.batch();
        batch.write_commit(legacy);
        batch.commit().unwrap();

        // With an empty leaf-hash index the legacy commit must be skipped.
        // Before the guard, this returned LogicalErr::CommitHashMismatch.
        runtime
            .verify_snapshot_commit_hashes(&snapshot)
            .expect("legacy commit (empty leaf hashes) must be skipped, not recomputed");
    }
}
