use std::{collections::BTreeMap, ops::RangeInclusive, sync::Arc};

use crate::core::{
    CommitHashBuilder, LogId, PageCount, PageIdx, SegmentId, VolumeId,
    commit::{Commit, LeafHashIndex, SegmentIdx},
    commit_hash::CommitHash,
    logref::LogRef,
    lsn::LSN,
};
use bytes::Bytes;
use splinter_rs::{Optimizable, PartitionRead, Splinter};
use thin_vec::thin_vec;
use tokio::task::spawn_blocking;
use tryiter::TryIteratorExt;

use crate::{
    GraftErr, LogicalErr,
    local::fjall_storage::FjallStorage,
    remote::{Remote, RemoteErr, segment::SegmentBuilder},
    rt::action::{Action, FetchLog},
    snapshot::Snapshot,
    volume::PendingCommit,
};

/// Commits a Volume's local changes into its remote.
#[derive(Debug)]
pub struct RemoteCommit {
    pub vid: VolumeId,
    pub require_leaf_hashes: bool,
}

impl Action for RemoteCommit {
    async fn run(self, storage: Arc<FjallStorage>, remote: Arc<Remote>) -> Result<(), GraftErr> {
        // One push or pull at a time per volume.
        let sync_lock = storage.volume_sync_lock(&self.vid);
        let _sync_guard = sync_lock.lock().await;

        // first, check if we need to recover from a pending commit
        // we do this *before* plan since this may modify storage
        attempt_recovery(&storage, &remote, &self.vid, self.require_leaf_hashes).await?;

        let Some(plan) = plan_commit(&storage, &self.vid)? else {
            // nothing to commit
            return Ok(());
        };

        tracing::debug!(?plan, "RemoteCommit plan");

        // build & upload segment
        let (commit_hash, leaf_hashes, segment_idx, segment_chunks) = {
            let plan = plan.clone();
            let storage = storage.clone();
            let limit = remote.segment_size_limit();
            spawn_blocking(move || build_segment(storage, plan, limit))
                .await
                .expect("build_segment task failed")?
        };

        let segment_pages = segment_idx.page_count();
        let segment_idx = if segment_pages == PageCount::ZERO {
            None
        } else {
            remote
                .put_segment(segment_idx.sid(), segment_chunks)
                .await?;
            tracing::debug!(
                sid = %segment_idx.sid(),
                pages = %segment_pages,
                "RemoteCommit: uploaded segment to the remote"
            );
            Some(segment_idx)
        };

        #[cfg(feature = "precept")]
        precept::sometimes_fault!(
            "RemoteCommit: before prepare",
            crate::fault::fault_crash(),
            { "vid": self.vid }
        );

        // make final preparations before pushing to the remote.
        // these preparations include checking preconditions and setting
        // pending_commit on the Volume
        storage.read_write().remote_commit_prepare(
            &self.vid,
            &plan.local,
            plan.commit_ref.log(),
            PendingCommit {
                local: *plan.lsns.end(),
                commit: plan.commit_ref.lsn,
                commit_hash: commit_hash.clone(),
            },
        )?;

        // detect implicit checkpoint: if we're uploading all pages, this is a checkpoint
        let maybe_checkpoint = if segment_pages == plan.page_count {
            thin_vec![plan.commit_ref.lsn]
        } else {
            thin_vec![]
        };

        let commit = Commit::new(
            plan.commit_ref.log().clone(),
            plan.commit_ref.lsn(),
            plan.page_count,
        )
        .with_commit_hash(Some(commit_hash.clone()))
        .with_segment_idx(segment_idx)
        .with_checkpoints(maybe_checkpoint)
        .with_leaf_hashes(leaf_hashes)
        .with_leaf_hashes_required(true);

        #[cfg(feature = "precept")]
        precept::sometimes_fault!(
            "RemoteCommit: before commit",
            crate::fault::fault_crash(),
            { "vid": self.vid }
        );

        // issue the remote commit!
        let result = remote.put_commit(&commit).await;

        #[cfg(feature = "precept")]
        precept::sometimes_fault!(
            "RemoteCommit: after commit",
            crate::fault::fault_crash(),
            { "vid": self.vid }
        );

        match result {
            Ok(()) => {
                tracing::debug!(
                    log = %commit.log,
                    lsn = %commit.lsn,
                    page_count = %commit.page_count,
                    commit_hash = ?commit.commit_hash,
                    "successfully pushed commit to the remote"
                );

                storage
                    .read_write()
                    .remote_commit_success(&self.vid, commit)?;

                Ok(())
            }
            Err(err) if err.precondition_failed() => {
                tracing::debug!(
                    ?err,
                    "RemoteCommit: precondition failed, attempting recovery"
                );
                // The commit already exists on the remote. This could be because:
                // 1. Someone (including us) pushed the same commit (idempotency)
                // 2. Someone (including us) pushed a DIFFERENT commit (divergence)
                attempt_recovery(&storage, &remote, &self.vid, self.require_leaf_hashes).await
            }
            Err(err) => {
                // if any other error occurs, we leave the pending_commit in place and fail the job.
                // this allows the `recover_pending_commit` job to run at a later
                // point which will attempt to figure out if the commit was
                // successful on the remote or not
                Err(err.into())
            }
        }
    }
}

#[derive(Debug, Clone)]
struct CommitPlan {
    local: LogId,
    lsns: RangeInclusive<LSN>,
    commit_ref: LogRef,
    page_count: PageCount,
}

fn plan_commit(storage: &FjallStorage, vid: &VolumeId) -> Result<Option<CommitPlan>, GraftErr> {
    let reader = storage.read();
    let volume = reader.volume(vid)?;

    if volume.pending_commit().is_some() {
        // this should have been handled earlier
        return Err(LogicalErr::VolumeNeedsRecovery(volume.vid).into());
    }

    let Some(latest_local) = reader.latest_lsn(&volume.local)? else {
        // nothing to push
        return Ok(None);
    };
    let latest_remote = reader.latest_lsn(&volume.remote)?;

    let page_count = reader
        .page_count(&volume.local, latest_local)?
        .expect("BUG: no page count for commit");

    let Some(sync) = volume.sync() else {
        // this is the first time we are pushing this volume to the remote.
        // Another volume may have fetched this log since this one opened, in
        // which case the remote already has commits this volume never saw.
        if latest_remote.is_some() {
            return Err(LogicalErr::VolumeDiverged(volume.vid).into());
        }
        return Ok(Some(CommitPlan {
            local: volume.local.clone(),
            lsns: LSN::FIRST..=latest_local,
            commit_ref: LogRef::new(volume.remote, LSN::FIRST),
            page_count,
        }));
    };

    // calculate which LSNs we need to sync
    let Some(local_lsns) = volume.local_changes(Some(latest_local)) else {
        // nothing to push
        return Ok(None);
    };

    // check for divergence
    if volume.remote_changes(latest_remote).is_some() {
        // the remote and local logs have diverged
        let status = volume.status(Some(latest_local), latest_remote);
        tracing::debug!(%status, "volume {} has diverged", volume.local);
        return Err(LogicalErr::VolumeDiverged(volume.vid).into());
    }

    // calculate the commit lsn
    let commit_lsn = sync.remote.next();

    Ok(Some(CommitPlan {
        local: volume.local.clone(),
        lsns: local_lsns,
        commit_ref: LogRef::new(volume.remote.clone(), commit_lsn),
        page_count,
    }))
}

fn build_segment(
    storage: Arc<FjallStorage>,
    plan: CommitPlan,
    size_limit: Option<u64>,
) -> Result<(CommitHash, LeafHashIndex, SegmentIdx, Vec<Bytes>), GraftErr> {
    let reader = storage.read();

    // built a snapshot which only matches the LSNs we want to
    // include in the segment
    let snapshot = Snapshot::new(plan.local.clone(), plan.lsns.clone(), plan.page_count);

    // collect all of the segment pages, only keeping the newest (first) page
    // for each unique pageidx
    let page_count = plan.page_count;
    let mut pages = BTreeMap::new();
    let mut pageset = Splinter::default();
    let mut commits = reader.commit_headers(&snapshot);
    while let Some(stored) = commits.try_next()? {
        // A forked commit carries the leaf hashes of its source. Its pages
        // are checked against them before they are hashed again for the
        // remote, so changed bytes never receive a fresh commitment.
        // An unverified row was stored without a checked binding. Any
        // binding it claims must hold before its leaves are relied on.
        // Ordinary local commits claim none.
        if !stored.verified {
            stored.header.verify_leaf_index(None)?;
        }
        let hashes = stored.has_leaf_hashes().then(|| stored.page_hashes());
        let commit = stored.header;
        if let Some(idx) = commit.segment_idx {
            let mut commit_pages = idx.pageset;

            // truncate any pages in this commit that extend beyond the page count
            if commit_pages.last().map(|idx| idx.pages()) > Some(page_count) {
                commit_pages.truncate(page_count);
            }

            // figure out which pages we haven't seen
            let outstanding = commit_pages.inner() - &pageset;
            // load all of the outstanding pages
            for pageidx in outstanding.iter() {
                // SAFETY: outstanding is built from a set of valid PageIdxs
                let pageidx = unsafe { PageIdx::new_unchecked(pageidx) };
                assert!(
                    plan.page_count.contains(pageidx),
                    "BUG: page is out of range for volume"
                );
                let page = reader
                    .read_page(idx.sid.clone(), pageidx)?
                    .ok_or_else(|| LogicalErr::PageNotFound { sid: idx.sid.clone(), pageidx })?;
                if let Some(hashes) = &hashes {
                    hashes.verify_page(&reader, &idx.sid, pageidx, &page)?;
                }
                pages.insert(pageidx, page);
            }
            // update the pageset accordingly
            pageset |= outstanding;
        }

        // we can early-terminate if we happen to see the entire volume.
        // this can happen if this push includes a checkpoint.
        if pageset.cardinality() == page_count.to_usize() {
            break;
        }
    }

    // optimize the pageset
    pageset.optimize();

    assert_eq!(
        pageset.cardinality(),
        pages.len(),
        "BUG: pageset cardinality doesn't match number of pages in segment"
    );

    // The commit carries 36 bytes of leaf index per page. Refuse a push
    // whose commit would exceed the size limit before uploading anything.
    let index_bytes = (pages.len() as u64).saturating_mul(36);
    if index_bytes.saturating_add(1024 * 1024) > crate::remote::MAX_COMMIT_BYTES {
        return Err(RemoteErr::CommitTooLarge {
            commit: plan.commit_ref,
            limit: crate::remote::MAX_COMMIT_BYTES,
        }
        .into());
    }

    let mut segment_builder = SegmentBuilder::new();
    let mut commithash_builder = CommitHashBuilder::new(
        plan.commit_ref.log().clone(),
        plan.commit_ref.lsn(),
        plan.page_count,
        PageCount::new(pages.len() as u32),
    );

    let sid = SegmentId::random();

    let mut batch = storage.batch();
    for (pageidx, page) in pages {
        commithash_builder.write_page(pageidx, &page);
        segment_builder.write(pageidx, &page);

        #[cfg(feature = "precept")]
        precept::sometimes_fault!(
            "RemoteCommit: skipping segment cache",
            continue,
            { "sid": sid }
        );

        // we immediately cache the new segment's pages into storage, as new
        // Snapshots will read from the new commits rather than the local
        // commits.
        batch.write_page(sid.clone(), pageidx, page);
    }

    let (commit_hash, leaf_hashes) = commithash_builder.build_with_leaf_hashes();
    let (frames, chunks) = segment_builder.finish();
    // Refuse an oversized segment before caching its pages, so a push that
    // can never succeed does not leave a copy behind on every attempt.
    let size = chunks
        .iter()
        .fold(0u64, |n, chunk| n.saturating_add(chunk.len() as u64));
    if let Some(limit) = size_limit
        && size > limit
    {
        return Err(RemoteErr::SegmentTooLarge { sid, size, limit }.into());
    }
    let idx = SegmentIdx::new(sid, pageset.into()).with_frames(frames);

    batch.commit()?;

    Ok((commit_hash, leaf_hashes, idx, chunks))
}

/// Attempts to recover from a remote commit conflict by checking the remote
/// for the commit we tried to push.
async fn attempt_recovery(
    storage: &Arc<FjallStorage>,
    remote: &Arc<Remote>,
    vid: &VolumeId,
    require_leaf_hashes: bool,
) -> Result<(), GraftErr> {
    let reader = storage.read();
    let volume = reader.volume(vid)?;

    #[cfg(feature = "precept")]
    precept::sometimes_fault!(
        "RemoteCommit: attempting recovery",
        crate::fault::fault_crash(),
        { "vid": vid }
    );

    if volume.pending_commit.is_some() {
        // If we have a pending commit, we need to fetch the remote log to see
        // if our pending commit already landed.
        FetchLog {
            log: volume.remote.clone(),
            max_lsn: None,
            leaf_hash_min_lsn: require_leaf_hashes.then_some(LSN::FIRST),
        }
        .run(storage.clone(), remote.clone())
        .await?;

        storage.read_write().recover_pending_commit(vid)?;
        Ok(())
    } else {
        // recovery not needed
        Ok(())
    }
}
