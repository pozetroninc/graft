#![cfg(feature = "testutil")]

use std::sync::Arc;

use graft::{
    GraftErr, LogicalErr,
    core::{
        CommitHashBuilder, LeafHashIndex, LogId, PageCount, PageIdx, SegmentId, commit::Commit,
        lsn::LSN, page::Page,
    },
    local::fjall_storage::FjallStorage,
    remote::{Remote, RemoteConfig},
    rt::runtime::Runtime,
    volume::Volume,
    volume_reader::VolumeRead,
    volume_writer::VolumeWrite,
};

struct Fixture {
    tokio: tokio::runtime::Runtime,
    remote: Arc<Remote>,
    log: LogId,
}

impl Fixture {
    fn new() -> Self {
        Self {
            tokio: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap(),
            remote: Arc::new(RemoteConfig::Memory.build().unwrap()),
            log: LogId::random(),
        }
    }

    fn runtime(&self, storage: Arc<FjallStorage>, strict: bool) -> Runtime {
        Runtime::new(
            self.tokio.handle().clone(),
            self.remote.clone(),
            storage,
            None,
            strict,
        )
    }

    fn peer(&self, strict: bool) -> (Runtime, Volume) {
        let runtime = self.runtime(Arc::new(FjallStorage::open_temporary().unwrap()), strict);
        let volume = runtime
            .volume_open(None, None, Some(self.log.clone()))
            .unwrap();
        (runtime, volume)
    }

    fn push_page(runtime: &Runtime, volume: &Volume, fill: u8) {
        let mut writer = runtime.volume_writer(volume.vid.clone()).unwrap();
        writer
            .write_page(PageIdx::FIRST, Page::test_filled(fill))
            .unwrap();
        writer.commit().unwrap();
        runtime.volume_push(volume.vid.clone()).unwrap();
    }

    fn replace(&self, commit: &Commit) {
        self.tokio
            .block_on(self.remote.testonly_replace_commit(commit))
            .unwrap();
    }

    fn publish_legacy_commit(&self) {
        let (writer, volume) = self.peer(false);
        Self::push_page(&writer, &volume, 0x11);
        let commit = writer
            .get_commit(&self.log, LSN::FIRST)
            .unwrap()
            .unwrap()
            .with_leaf_hashes(Default::default())
            .with_leaf_hashes_required(false);
        self.tokio
            .block_on(self.remote.testonly_replace_commit(&commit))
            .unwrap();
    }
}

#[test]
fn hydrate_after_overwrite() {
    let fixture = Fixture::new();
    let (writer, volume) = fixture.peer(false);
    Fixture::push_page(&writer, &volume, 0x11);
    Fixture::push_page(&writer, &volume, 0x22);

    let (reader, volume) = fixture.peer(false);
    reader.volume_pull(volume.vid.clone()).unwrap();
    let snapshot = reader.volume_snapshot(&volume.vid).unwrap();
    reader.snapshot_hydrate(snapshot.clone()).unwrap();
    reader.verify_snapshot_commit_hashes(&snapshot).unwrap();
    assert_eq!(
        reader
            .volume_reader(volume.vid)
            .unwrap()
            .read_page(PageIdx::FIRST)
            .unwrap(),
        Page::test_filled(0x22)
    );
}

#[test]
fn fetch_verifies_commit_before_storage() {
    let fixture = Fixture::new();
    let (writer, volume) = fixture.peer(false);
    Fixture::push_page(&writer, &volume, 0x11);
    let commit = writer
        .get_commit(&fixture.log, LSN::FIRST)
        .unwrap()
        .unwrap()
        .with_leaf_hashes(LeafHashIndex::new(&[(PageIdx::FIRST, [0; 32])]));
    fixture
        .tokio
        .block_on(fixture.remote.testonly_replace_commit(&commit))
        .unwrap();
    let (reader, volume) = fixture.peer(false);
    assert!(matches!(
        reader.volume_pull(volume.vid),
        Err(GraftErr::Logical(LogicalErr::CommitHashMismatch { .. }))
    ));
    assert!(
        reader
            .get_commit(&fixture.log, LSN::FIRST)
            .unwrap()
            .is_none()
    );
}

#[test]
fn strict_reads_unpushed_local_page() {
    let fixture = Fixture::new();
    let (runtime, volume) = fixture.peer(true);
    let mut writer = runtime.volume_writer(volume.vid).unwrap();
    writer
        .write_page(PageIdx::FIRST, Page::test_filled(0x11))
        .unwrap();
    let reader = writer.commit().unwrap();
    assert_eq!(
        reader.read_page(PageIdx::FIRST).unwrap(),
        Page::test_filled(0x11)
    );
}

#[test]
fn strict_rejects_uncached_legacy_page() {
    let fixture = Fixture::new();
    fixture.publish_legacy_commit();
    let storage = Arc::new(FjallStorage::open_temporary().unwrap());
    let permissive = fixture.runtime(storage.clone(), false);
    let volume = permissive
        .volume_open(None, None, Some(fixture.log.clone()))
        .unwrap();
    permissive.volume_pull(volume.vid.clone()).unwrap();

    let strict = fixture.runtime(storage, true);
    let reader = strict.volume_reader(volume.vid).unwrap();
    assert!(matches!(
        reader.read_page(PageIdx::FIRST),
        Err(GraftErr::Logical(LogicalErr::MissingLeafHashes { .. }))
    ));
    assert!(
        strict
            .snapshot_missing_pages(reader.snapshot())
            .unwrap()
            .contains(PageIdx::FIRST)
    );
    assert!(matches!(
        strict.snapshot_hydrate(reader.snapshot().clone()),
        Err(GraftErr::Logical(LogicalErr::MissingLeafHashes { .. }))
    ));
}

#[test]
fn strict_push_recovery_rejects_legacy_commit() {
    let fixture = Fixture::new();
    fixture.publish_legacy_commit();
    let (strict, volume) = fixture.peer(true);
    let mut writer = strict.volume_writer(volume.vid.clone()).unwrap();
    writer
        .write_page(PageIdx::FIRST, Page::test_filled(0x11))
        .unwrap();
    writer.commit().unwrap();
    assert!(matches!(
        strict.volume_push(volume.vid),
        Err(GraftErr::Logical(LogicalErr::MissingLeafHashes { .. }))
    ));
    assert!(
        strict
            .get_commit(&fixture.log, LSN::FIRST)
            .unwrap()
            .is_none()
    );
}

#[test]
fn hydrate_after_truncation() {
    let fixture = Fixture::new();
    let (writer, volume) = fixture.peer(false);
    let mut transaction = writer.volume_writer(volume.vid.clone()).unwrap();
    transaction
        .write_page(PageIdx::FIRST.saturating_next(), Page::test_filled(2))
        .unwrap();
    transaction.commit().unwrap();
    writer.volume_push(volume.vid.clone()).unwrap();

    let mut transaction = writer.volume_writer(volume.vid.clone()).unwrap();
    transaction
        .write_page(PageIdx::FIRST, Page::test_filled(1))
        .unwrap();
    transaction.soft_truncate(PageIdx::FIRST.pages()).unwrap();
    transaction.commit().unwrap();
    writer.volume_push(volume.vid).unwrap();

    let (peer, volume) = fixture.peer(false);
    peer.volume_pull(volume.vid.clone()).unwrap();
    let reader = peer.volume_reader(volume.vid).unwrap();
    peer.snapshot_hydrate(reader.snapshot().clone()).unwrap();
    assert_eq!(reader.page_count(), PageIdx::FIRST.pages());
    assert_eq!(
        reader.read_page(PageIdx::FIRST).unwrap(),
        Page::test_filled(1)
    );
}

#[test]
fn fetch_boundary_survives_reopen_without_a_volume() {
    let fixture = Fixture::new();
    let (writer, volume) = fixture.peer(false);
    Fixture::push_page(&writer, &volume, 1);
    let path = tempfile::tempdir().unwrap();
    {
        let reader = fixture.runtime(Arc::new(FjallStorage::open(path.path()).unwrap()), false);
        reader.fetch_log(fixture.log.clone(), None, None).unwrap();
    }

    Fixture::push_page(&writer, &volume, 2);
    let second = LSN::FIRST.next();
    let legacy = writer
        .get_commit(&fixture.log, second)
        .unwrap()
        .unwrap()
        .with_leaf_hashes(Default::default())
        .with_leaf_hashes_required(false);
    fixture.replace(&legacy);
    let reader = fixture.runtime(Arc::new(FjallStorage::open(path.path()).unwrap()), false);
    assert!(matches!(reader.fetch_log(fixture.log.clone(), None, None),
        Err(GraftErr::Logical(LogicalErr::MissingLeafHashes { lsn, min_lsn, .. }))
        if lsn == second && min_lsn == LSN::FIRST));
    assert!(reader.get_commit(&fixture.log, second).unwrap().is_none());
}

#[test]
fn flag_requires_hashes_on_the_flagged_commit() {
    let fixture = Fixture::new();
    let (writer, volume) = fixture.peer(false);
    Fixture::push_page(&writer, &volume, 1);
    let bad = writer
        .get_commit(&fixture.log, LSN::FIRST)
        .unwrap()
        .unwrap()
        .with_leaf_hashes(Default::default());
    assert!(bad.leaf_hashes_required && bad.segment_idx.is_some());
    fixture.replace(&bad);
    let (reader, _) = fixture.peer(false);
    assert!(matches!(
        reader.fetch_log(fixture.log.clone(), None, None),
        Err(GraftErr::Logical(LogicalErr::MissingLeafHashes { .. }))
    ));
    assert!(
        reader
            .get_commit(&fixture.log, LSN::FIRST)
            .unwrap()
            .is_none()
    );
    // The rejected commit must not establish a boundary.
    fixture.replace(&bad.with_leaf_hashes_required(false));
    reader.fetch_log(fixture.log, None, None).unwrap();
}

#[test]
fn strict_hydrates_a_page_count_only_push() {
    let fixture = Fixture::new();
    let (writer, volume) = fixture.peer(false);
    Fixture::push_page(&writer, &volume, 1);
    let mut tx = writer.volume_writer(volume.vid.clone()).unwrap();
    tx.soft_truncate(PageCount::ZERO).unwrap();
    tx.commit().unwrap();
    writer.volume_push(volume.vid).unwrap();
    let (reader, volume) = fixture.peer(true);
    reader.volume_pull(volume.vid.clone()).unwrap();
    reader
        .snapshot_hydrate(reader.volume_snapshot(&volume.vid).unwrap())
        .unwrap();
    let empty = reader
        .get_commit(&fixture.log, LSN::FIRST.next())
        .unwrap()
        .unwrap();
    assert!(empty.segment_idx.is_none());
}

#[test]
fn flagged_empty_commit_checks_hash_and_establishes_boundary() {
    let fixture = Fixture::new();
    let (writer, volume) = fixture.peer(false);
    Fixture::push_page(&writer, &volume, 1);
    let with_pages = writer
        .get_commit(&fixture.log, LSN::FIRST)
        .unwrap()
        .unwrap();
    let empty = with_pages
        .clone()
        .with_segment_idx(None)
        .with_leaf_hashes(Default::default());
    fixture.replace(&empty);
    let (reader, _) = fixture.peer(false);
    assert!(matches!(
        reader.fetch_log(fixture.log.clone(), None, None),
        Err(GraftErr::Logical(LogicalErr::CommitHashMismatch { .. }))
    ));
    fixture.replace(&empty.clone().with_commit_hash(None));
    assert!(matches!(
        reader.fetch_log(fixture.log.clone(), None, None),
        Err(GraftErr::Logical(LogicalErr::InvalidMerkleCommit { .. }))
    ));
    let hash = CommitHashBuilder::new(
        fixture.log.clone(),
        LSN::FIRST,
        empty.page_count,
        PageCount::ZERO,
    )
    .build();
    fixture.replace(&empty.with_commit_hash(Some(hash)));
    reader.fetch_log(fixture.log.clone(), None, None).unwrap();
    fixture.replace(
        &with_pages
            .with_lsn(LSN::FIRST.next())
            .with_leaf_hashes(Default::default())
            .with_leaf_hashes_required(false),
    );
    assert!(matches!(
        reader.fetch_log(fixture.log, None, None),
        Err(GraftErr::Logical(LogicalErr::MissingLeafHashes { .. }))
    ));
}

#[test]
fn checkpoint_refetch_preserves_stored_commit() {
    let fixture = Fixture::new();
    let (writer, volume) = fixture.peer(false);
    Fixture::push_page(&writer, &volume, 1);
    let first = writer
        .get_commit(&fixture.log, LSN::FIRST)
        .unwrap()
        .unwrap();
    assert!(first.is_checkpoint());
    let (reader, _) = fixture.peer(false);
    reader.fetch_log(fixture.log.clone(), None, None).unwrap();
    Fixture::push_page(&writer, &volume, 2);
    let mut second = writer
        .get_commit(&fixture.log, first.lsn.next())
        .unwrap()
        .unwrap();
    second.checkpoints.push(first.lsn);
    fixture.replace(&second);

    let mut changed_segment = first.clone();
    changed_segment.segment_idx.as_mut().unwrap().sid = SegmentId::random();
    let mut builder = CommitHashBuilder::new(
        fixture.log.clone(),
        first.lsn,
        first.page_count,
        PageIdx::FIRST.pages(),
    );
    builder.write_page(PageIdx::FIRST, &Page::test_filled(3));
    let (hash, leaves) = builder.build_with_leaf_hashes();
    let changed_pages = changed_segment
        .clone()
        .with_commit_hash(Some(hash))
        .with_leaf_hashes(leaves);
    for changed in [
        changed_segment,
        changed_pages,
        first.clone().with_checkpoints(Default::default()),
    ] {
        fixture.replace(&changed);
        assert!(matches!(reader.fetch_log(fixture.log.clone(), None, None),
            Err(GraftErr::Logical(LogicalErr::StoredCommitMismatch { commit })) if commit == first.logref()));
        assert_eq!(
            reader.get_commit(&fixture.log, first.lsn).unwrap(),
            Some(first.clone())
        );
        assert!(
            reader
                .get_commit(&fixture.log, second.lsn)
                .unwrap()
                .is_none()
        );
    }
    // Re-fetch the implicit checkpoint produced by the real push path.
    fixture.replace(&first);
    reader.fetch_log(fixture.log.clone(), None, None).unwrap();
    assert_eq!(
        reader.get_commit(&fixture.log, second.lsn).unwrap(),
        Some(second)
    );
}

#[test]
fn invalid_checkpoint_reference_rolls_back_fetch() {
    let fixture = Fixture::new();
    let (writer, volume) = fixture.peer(false);
    Fixture::push_page(&writer, &volume, 1);
    let mut first = writer
        .get_commit(&fixture.log, LSN::FIRST)
        .unwrap()
        .unwrap();
    first.checkpoints.push(first.lsn.next());
    fixture.replace(&first);
    let (reader, volume) = fixture.peer(false);
    assert!(matches!(
        reader.fetch_log(fixture.log.clone(), None, None),
        Err(GraftErr::Logical(LogicalErr::InvalidCheckpoint { .. }))
    ));
    assert!(
        reader
            .get_commit(&fixture.log, first.lsn)
            .unwrap()
            .is_none()
    );
    assert!(
        reader
            .volume_get(&volume.vid)
            .unwrap()
            .leaf_hash_min_lsn
            .is_none()
    );
}

#[test]
fn strict_hydration_checks_previously_cached_empty_commit() {
    let fixture = Fixture::new();
    let (writer, volume) = fixture.peer(false);
    Fixture::push_page(&writer, &volume, 1);
    let legacy = writer
        .get_commit(&fixture.log, LSN::FIRST)
        .unwrap()
        .unwrap()
        .with_leaf_hashes_required(false)
        .with_leaf_hashes(Default::default())
        .with_segment_idx(None);
    fixture.replace(&legacy);
    let storage = Arc::new(FjallStorage::open_temporary().unwrap());
    let permissive = fixture.runtime(storage.clone(), false);
    let volume = permissive
        .volume_open(None, None, Some(fixture.log.clone()))
        .unwrap();
    permissive.volume_pull(volume.vid.clone()).unwrap();
    let snapshot = permissive.volume_snapshot(&volume.vid).unwrap();
    assert!(matches!(
        fixture.runtime(storage, true).snapshot_hydrate(snapshot),
        Err(GraftErr::Logical(LogicalErr::CommitHashMismatch { .. }))
    ));
}

#[test]
fn fetch_pull_and_hydrate_old_empty_segment() {
    use graft::core::{commit::SegmentIdx, pageset::PageSet};
    let fixture = Fixture::new();
    let (writer, volume) = fixture.peer(false);
    Fixture::push_page(&writer, &volume, 42);
    let count = PageCount::new(2);
    let mut tx = writer.volume_writer(volume.vid.clone()).unwrap();
    tx.soft_truncate(count).unwrap();
    tx.commit().unwrap();
    writer.volume_push(volume.vid).unwrap();

    let lsn = LSN::FIRST.next();
    let mut old = writer.get_commit(&fixture.log, lsn).unwrap().unwrap();
    assert!(old.segment_idx.is_none() && old.leaf_hashes.is_empty() && old.leaf_hashes_required);
    let sid = SegmentId::random();
    fixture
        .tokio
        .block_on(fixture.remote.put_segment(&sid, []))
        .unwrap();
    old.segment_idx = Some(SegmentIdx::new(sid, PageSet::EMPTY));
    fixture.replace(&old);

    for strict in [false, true] {
        let (reader, volume) = fixture.peer(strict);
        reader.fetch_log(fixture.log.clone(), None, None).unwrap();
        assert_eq!(
            reader.get_commit(&fixture.log, lsn).unwrap().as_ref(),
            Some(&old)
        );
        reader.volume_pull(volume.vid.clone()).unwrap();
        let snapshot = reader.volume_snapshot(&volume.vid).unwrap();
        assert_eq!(snapshot.page_count, count);
        reader.snapshot_hydrate(snapshot.clone()).unwrap();
        reader.verify_snapshot_commit_hashes(&snapshot).unwrap();
    }

    // The earlier page-bearing commit still establishes a boundary when the
    // empty-segment commit omits the flag.
    let wrong_hash = writer
        .get_commit(&fixture.log, LSN::FIRST)
        .unwrap()
        .unwrap()
        .commit_hash;
    fixture.replace(
        &old.with_leaf_hashes_required(false)
            .with_commit_hash(wrong_hash),
    );
    let (reader, _) = fixture.peer(false);
    assert!(matches!(
        reader.fetch_log(fixture.log, None, None),
        Err(GraftErr::Logical(LogicalErr::CommitHashMismatch { .. }))
    ));
}

#[test]
fn strict_snapshot_verification_checks_cached_empty_segment() {
    use graft::core::{commit::SegmentIdx, pageset::PageSet};

    let fixture = Fixture::new();
    let legacy = Commit::new(fixture.log.clone(), LSN::FIRST, PageCount::ZERO)
        .with_segment_idx(Some(SegmentIdx::new(SegmentId::random(), PageSet::EMPTY)));
    fixture.replace(&legacy);
    let storage = Arc::new(FjallStorage::open_temporary().unwrap());
    let permissive = fixture.runtime(storage.clone(), false);
    let volume = permissive
        .volume_open(None, None, Some(fixture.log.clone()))
        .unwrap();
    permissive.volume_pull(volume.vid.clone()).unwrap();
    let snapshot = permissive.volume_snapshot(&volume.vid).unwrap();
    let strict = fixture.runtime(storage, true);
    assert!(matches!(
        strict.verify_snapshot_commit_hashes(&snapshot),
        Err(GraftErr::Logical(LogicalErr::InvalidMerkleCommit { .. }))
    ));
}

/// Median of five batches of warm reads through the normal volume reader.
#[test]
#[ignore = "release timing measurement"]
fn cached_read_timing() {
    use std::{hint::black_box, time::Instant};

    for count in [10, 2_000, 40_000] {
        let fixture = Fixture::new();
        let (runtime, volume) = fixture.peer(false);
        let mut tx = runtime.volume_writer(volume.vid.clone()).unwrap();
        for i in 1..=count {
            tx.write_page(PageIdx::try_new(i).unwrap(), Page::test_filled(42))
                .unwrap();
        }
        tx.commit().unwrap();
        runtime.volume_push(volume.vid.clone()).unwrap();
        let reader = runtime.volume_reader(volume.vid).unwrap();
        let pageidx = PageIdx::try_new(count / 2).unwrap();
        assert_eq!(reader.read_page(pageidx).unwrap(), Page::test_filled(42));
        let mut samples = [0.0; 5];
        for sample in &mut samples {
            let start = Instant::now();
            for _ in 0..2_000 {
                black_box(reader.read_page(black_box(pageidx)).unwrap());
            }
            *sample = start.elapsed().as_secs_f64() * 1e6 / 2_000.0;
        }
        samples.sort_by(f64::total_cmp);
        eprintln!(
            "{count} pages: {:.2} us/read (samples {samples:.2?})",
            samples[2]
        );
    }
}

#[test]
fn cached_read_and_hydrate_reject_changed_page_bytes() {
    let fixture = Fixture::new();
    let (writer, volume) = fixture.peer(false);
    Fixture::push_page(&writer, &volume, 1);
    let (peer, volume) = fixture.peer(true);
    peer.volume_pull(volume.vid.clone()).unwrap();
    let reader = peer.volume_reader(volume.vid).unwrap();
    assert_eq!(
        reader.read_page(PageIdx::FIRST).unwrap(),
        Page::test_filled(1)
    );
    assert!(
        peer.storage_for_test()
            .corrupt_page(reader.snapshot(), PageIdx::FIRST, Page::test_filled(2))
            .unwrap()
    );
    assert!(matches!(
        reader.read_page(PageIdx::FIRST),
        Err(GraftErr::Logical(LogicalErr::PageIntegrity { .. }))
    ));
    assert!(matches!(
        peer.snapshot_hydrate(reader.snapshot().clone()),
        Err(GraftErr::Logical(LogicalErr::PageIntegrity { .. }))
    ));
}

fn push_pages(runtime: &Runtime, volume: &Volume, pages: &[(u32, u8)]) {
    let mut writer = runtime.volume_writer(volume.vid.clone()).unwrap();
    for (idx, fill) in pages {
        writer
            .write_page(PageIdx::try_new(*idx).unwrap(), Page::test_filled(*fill))
            .unwrap();
    }
    writer.commit().unwrap();
    runtime.volume_push(volume.vid.clone()).unwrap();
}

/// Moves the single leaf of LSN 2 to page `to`, keeping its leaf hash value
/// and commit hash.
fn relabel_second_commit(fixture: &Fixture, writer: &Runtime, to: u32) -> Commit {
    use graft::core::{commit::SegmentIdx, pageset::PageSet};
    let genuine = writer
        .get_commit(&fixture.log, LSN::FIRST.next())
        .unwrap()
        .unwrap();
    let (_, leaf) = genuine.leaf_hashes.iter().next().unwrap();
    let to = PageIdx::try_new(to).unwrap();
    let seg = genuine.segment_idx().unwrap();
    let relabelled = genuine
        .clone()
        .with_segment_idx(Some(
            SegmentIdx::new(seg.sid().clone(), PageSet::from_range(to..=to))
                // Keep the frame index consistent with the moved page, so the
                // commit is structurally valid and only its binding is wrong.
                .with_frames(
                    seg.frames
                        .iter()
                        .map(|frame| {
                            graft::core::commit::SegmentFrameIdx::new(frame.frame_size(), to)
                        })
                        .collect(),
                ),
        ))
        .with_leaf_hashes(LeafHashIndex::new(&[(to, leaf)]));
    assert_eq!(relabelled.commit_hash, genuine.commit_hash);
    assert_ne!(relabelled, genuine);
    relabelled
}

/// Pulls into a fresh strict reader, returning the error and checking that no
/// commit was stored.
fn pull_rejected(fixture: &Fixture, lsns: u64) -> LogicalErr {
    let (reader, volume) = fixture.peer(true);
    let err = match reader.volume_pull(volume.vid) {
        Err(GraftErr::Logical(err)) => err,
        other => panic!("expected the pull to be rejected, got {other:?}"),
    };
    for lsn in 1..=lsns {
        let lsn = LSN::new(lsn);
        assert!(reader.get_commit(&fixture.log, lsn).unwrap().is_none());
    }
    err
}

#[test]
fn relabel_beyond_page_count_rejected_at_pull() {
    let fixture = Fixture::new();
    let (writer, volume) = fixture.peer(false);
    push_pages(&writer, &volume, &[(1, 0x11)]);
    push_pages(&writer, &volume, &[(1, 0x22)]);
    // Page 2 is beyond the page count of 1, so it is never read.
    fixture.replace(&relabel_second_commit(&fixture, &writer, 2));
    let err = pull_rejected(&fixture, 2);
    assert!(
        matches!(err, LogicalErr::InvalidMerkleCommit { ref commit } if commit.lsn() == LSN::FIRST.next()),
        "{err:?}"
    );
}

#[test]
fn relabel_to_shadowed_index_rejected_at_pull() {
    let fixture = Fixture::new();
    let (writer, volume) = fixture.peer(false);
    push_pages(&writer, &volume, &[(1, 0x11), (2, 0x12)]);
    push_pages(&writer, &volume, &[(2, 0x22)]);
    push_pages(&writer, &volume, &[(1, 0x31)]);
    // Page 1 is overwritten by LSN 3, so the relabelled leaf is never read.
    fixture.replace(&relabel_second_commit(&fixture, &writer, 1));
    let err = pull_rejected(&fixture, 3);
    assert!(
        matches!(err, LogicalErr::CommitHashMismatch { lsn, .. } if lsn == LSN::FIRST.next()),
        "{err:?}"
    );
}

#[test]
fn relabel_to_visible_index_rejected_at_pull() {
    let fixture = Fixture::new();
    let (writer, volume) = fixture.peer(false);
    push_pages(&writer, &volume, &[(1, 0x11), (2, 0x12)]);
    push_pages(&writer, &volume, &[(2, 0x22)]);
    fixture.replace(&relabel_second_commit(&fixture, &writer, 1));
    let err = pull_rejected(&fixture, 2);
    assert!(
        matches!(err, LogicalErr::CommitHashMismatch { lsn, .. } if lsn == LSN::FIRST.next()),
        "{err:?}"
    );
}

/// A commit hashed with the earlier construction (Merkle root over the raw
/// leaf hashes, without page-index binding) no longer verifies.
#[test]
fn raw_leaf_root_commit_hash_rejected_at_fetch() {
    use graft::core::commit_hash::{Blake3Algorithm, CommitHash, CommitMetadata};
    let fixture = Fixture::new();
    let (writer, volume) = fixture.peer(false);
    push_pages(&writer, &volume, &[(1, 0x11), (2, 0x12), (3, 0x13)]);
    let genuine = writer
        .get_commit(&fixture.log, LSN::FIRST)
        .unwrap()
        .unwrap();
    let leaves: Vec<[u8; 32]> = genuine.leaf_hashes.iter().map(|(_, leaf)| leaf).collect();
    let root = rs_merkle::MerkleTree::<Blake3Algorithm>::from_leaves(&leaves)
        .root()
        .unwrap();
    let metadata = CommitMetadata::new(
        fixture.log.clone(),
        LSN::FIRST,
        genuine.page_count,
        PageCount::new(leaves.len() as u32),
    );
    let mut bytes: [u8; 32] = blake3::hash(&[metadata.as_bytes(), &root].concat()).into();
    bytes[0] = b'C';
    let old = CommitHash::try_from(bytes).unwrap();
    assert_ne!(genuine.commit_hash.as_ref(), Some(&old));
    fixture.replace(&genuine.with_commit_hash(Some(old)));

    let (reader, _) = fixture.peer(false);
    assert!(matches!(
        reader.fetch_log(fixture.log.clone(), None, None),
        Err(GraftErr::Logical(LogicalErr::CommitHashMismatch { .. }))
    ));
    assert!(
        reader
            .get_commit(&fixture.log, LSN::FIRST)
            .unwrap()
            .is_none()
    );
}

/// A fork copies commits under a new log and LSN. The commit hash covers both,
/// so the fork must carry hashes for its own identity.
#[test]
fn fork_of_pushed_volume_hydrates_audits_and_pushes() {
    let fixture = Fixture::new();
    let (writer, volume) = fixture.peer(true);
    push_pages(&writer, &volume, &[(1, 0x11), (2, 0x22), (3, 0x55)]);
    push_pages(&writer, &volume, &[(2, 0x33)]);
    // A page-count-only commit.
    let mut w = writer.volume_writer(volume.vid.clone()).unwrap();
    w.soft_truncate(PageCount::new(2)).unwrap();
    w.commit().unwrap();
    writer.volume_push(volume.vid.clone()).unwrap();

    let source = writer.volume_snapshot(&volume.vid).unwrap();
    let fork = writer.volume_from_snapshot(&source).unwrap();
    let snapshot = writer.volume_snapshot(&fork.vid).unwrap();

    // Every Merkle commit was rebound to the fork's log.
    let mut merkle = 0;
    for lsn in 1..=3 {
        let commit = writer.get_commit(&fork.local, LSN::new(lsn)).unwrap();
        let Some(commit) = commit else { continue };
        let original = writer.get_commit(&fixture.log, commit.lsn).unwrap();
        if !commit.leaf_hashes.is_empty() {
            merkle += 1;
            assert_ne!(
                commit.commit_hash,
                original.and_then(|c| c.commit_hash),
                "the fork kept a hash bound to the source log"
            );
        }
    }
    assert_eq!(merkle, 2);
    // The page-count-only commit is bound to the fork's identity as well.
    let newest = snapshot.head().unwrap().1;
    let empty = writer.get_commit(&fork.local, newest).unwrap().unwrap();
    assert!(empty.leaf_hashes.is_empty());
    assert_eq!(
        empty.commit_hash,
        Some(
            CommitHashBuilder::new(
                fork.local.clone(),
                newest,
                empty.page_count,
                PageCount::ZERO
            )
            .build()
        )
    );

    writer.snapshot_hydrate(snapshot.clone()).unwrap();
    writer.verify_snapshot_commit_hashes(&snapshot).unwrap();
    let reader = writer.volume_reader(fork.vid.clone()).unwrap();
    assert_eq!(
        reader.read_page(PageIdx::FIRST).unwrap(),
        Page::test_filled(0x11)
    );
    assert_eq!(
        reader.read_page(PageIdx::try_new(2).unwrap()).unwrap(),
        Page::test_filled(0x33)
    );

    // The fork pushes to its own remote log, and a fresh strict client can
    // pull and hydrate it.
    writer.volume_push(fork.vid.clone()).unwrap();
    let peer = fixture.runtime(Arc::new(FjallStorage::open_temporary().unwrap()), true);
    let pulled = peer.volume_open(None, None, Some(fork.remote)).unwrap();
    peer.volume_pull(pulled.vid.clone()).unwrap();
    let pulled_snapshot = peer.volume_snapshot(&pulled.vid).unwrap();
    peer.snapshot_hydrate(pulled_snapshot.clone()).unwrap();
    peer.verify_snapshot_commit_hashes(&pulled_snapshot)
        .unwrap();
    assert_eq!(
        peer.volume_reader(pulled.vid)
            .unwrap()
            .read_page(PageIdx::try_new(2).unwrap())
            .unwrap(),
        Page::test_filled(0x33)
    );

    assert!(
        writer
            .storage_for_test()
            .corrupt_page(reader.snapshot(), PageIdx::FIRST, Page::test_filled(0x44))
            .unwrap()
    );
    assert!(matches!(
        reader.read_page(PageIdx::FIRST),
        Err(GraftErr::Logical(LogicalErr::PageIntegrity { .. }))
    ));
    assert!(matches!(
        writer.verify_snapshot_commit_hashes(&snapshot),
        Err(GraftErr::Logical(LogicalErr::PageIntegrity { .. }))
    ));
}

/// Pushing a fork hashes its pages again for the new remote log. The pages
/// must first match the leaf hashes carried over from the source.
#[test]
fn fork_push_rejects_changed_cached_page() {
    let fixture = Fixture::new();
    let (writer, volume) = fixture.peer(true);
    push_pages(&writer, &volume, &[(1, 0x11), (2, 0x22)]);
    let source = writer.volume_snapshot(&volume.vid).unwrap();
    let fork = writer.volume_from_snapshot(&source).unwrap();
    let snapshot = writer.volume_snapshot(&fork.vid).unwrap();
    assert!(
        writer
            .storage_for_test()
            .corrupt_page(&snapshot, PageIdx::FIRST, Page::test_filled(0x44))
            .unwrap()
    );
    let result = writer.volume_push(fork.vid.clone());
    assert!(
        matches!(
            result,
            Err(GraftErr::Logical(LogicalErr::PageIntegrity { .. }))
        ),
        "{result:?}"
    );
    // Nothing was published for the fork.
    assert!(
        fixture
            .tokio
            .block_on(fixture.remote.get_commit(&fork.remote, LSN::FIRST))
            .unwrap()
            .is_none()
    );
}

/// Legacy history cached by a permissive runtime, opened by a strict one.
fn permissive_legacy_store(fixture: &Fixture) -> (Arc<FjallStorage>, Volume) {
    fixture.publish_legacy_commit();
    let storage = Arc::new(FjallStorage::open_temporary().unwrap());
    let permissive = fixture.runtime(storage.clone(), false);
    let volume = permissive
        .volume_open(None, None, Some(fixture.log.clone()))
        .unwrap();
    permissive.volume_pull(volume.vid.clone()).unwrap();
    let snapshot = permissive.volume_snapshot(&volume.vid).unwrap();
    permissive.snapshot_hydrate(snapshot.clone()).unwrap();
    // The permissive runtime accepts its own history.
    permissive.verify_snapshot_commit_hashes(&snapshot).unwrap();
    permissive.volume_from_snapshot(&snapshot).unwrap();
    (storage, volume)
}

#[test]
fn strict_audit_rejects_cached_legacy_pages() {
    let fixture = Fixture::new();
    let (storage, volume) = permissive_legacy_store(&fixture);
    let strict = fixture.runtime(storage, true);
    let snapshot = strict.volume_snapshot(&volume.vid).unwrap();
    let result = strict.verify_snapshot_commit_hashes(&snapshot);
    assert!(
        matches!(
            result,
            Err(GraftErr::Logical(LogicalErr::MissingLeafHashes { .. }))
        ),
        "{result:?}"
    );
}

#[test]
fn strict_fork_rejects_cached_legacy_history() {
    let fixture = Fixture::new();
    let (storage, volume) = permissive_legacy_store(&fixture);
    let strict = fixture.runtime(storage, true);
    let snapshot = strict.volume_snapshot(&volume.vid).unwrap();
    let result = strict.volume_from_snapshot(&snapshot);
    assert!(
        matches!(
            result,
            Err(GraftErr::Logical(LogicalErr::MissingLeafHashes { .. }))
        ),
        "{result:?}"
    );
}

/// Older commits can hold pages beyond a later, smaller page count. A reader
/// of the smaller snapshot gets an empty page, as the writer does.
#[test]
fn read_beyond_page_count_after_shrink_is_empty() {
    let fixture = Fixture::new();
    let (runtime, volume) = fixture.peer(true);
    push_pages(&runtime, &volume, &[(1, 0x11), (2, 0x22), (3, 0x33)]);
    let mut writer = runtime.volume_writer(volume.vid.clone()).unwrap();
    writer.soft_truncate(PageCount::new(2)).unwrap();
    writer.commit().unwrap();
    runtime.volume_push(volume.vid.clone()).unwrap();

    let third = PageIdx::try_new(3).unwrap();
    let reader = runtime.volume_reader(volume.vid.clone()).unwrap();
    assert_eq!(reader.read_page(third).unwrap(), Page::EMPTY);

    // A fresh peer must not download the hidden page either.
    let (peer, pulled) = fixture.peer(true);
    peer.volume_pull(pulled.vid.clone()).unwrap();
    let reader = peer.volume_reader(pulled.vid).unwrap();
    assert_eq!(reader.read_page(third).unwrap(), Page::EMPTY);
    assert_eq!(
        reader.read_page(PageIdx::try_new(2).unwrap()).unwrap(),
        Page::test_filled(0x22)
    );
}

/// A remote commit whose frame index does not cover its page set is refused
/// when it is read, before any verification or storage.
#[test]
fn remote_commit_with_inconsistent_frames_is_rejected() {
    use graft::{core::commit::SegmentIdx, remote::RemoteErr};
    let fixture = Fixture::new();
    let (writer, volume) = fixture.peer(false);
    push_pages(&writer, &volume, &[(1, 0x11), (2, 0x22)]);
    let genuine = writer
        .get_commit(&fixture.log, LSN::FIRST)
        .unwrap()
        .unwrap();
    let seg = genuine.segment_idx().unwrap();
    let no_frames = genuine.clone().with_segment_idx(Some(SegmentIdx::new(
        seg.sid().clone(),
        seg.pageset().clone(),
    )));
    fixture.replace(&no_frames);

    let (reader, volume) = fixture.peer(false);
    let result = reader.volume_pull(volume.vid);
    assert!(
        matches!(
            result,
            Err(GraftErr::Remote(RemoteErr::InvalidCommit { .. }))
        ),
        "{result:?}"
    );
    assert!(
        reader
            .get_commit(&fixture.log, LSN::FIRST)
            .unwrap()
            .is_none()
    );
}

/// A fetch is rejected as a whole, but a Merkle binding that verified earlier
/// in it has been observed. The log keeps that boundary, so a later fetch
/// cannot accept a commit without a binding at that LSN.
#[test]
fn rejected_fetch_keeps_the_verified_boundary() {
    let fixture = Fixture::new();
    let (writer, volume) = fixture.peer(false);
    push_pages(&writer, &volume, &[(1, 0x11), (2, 0x12)]);
    push_pages(&writer, &volume, &[(2, 0x22)]);
    let first = writer
        .get_commit(&fixture.log, LSN::FIRST)
        .unwrap()
        .unwrap();
    let second = writer
        .get_commit(&fixture.log, LSN::FIRST.next())
        .unwrap()
        .unwrap();

    // LSN 1 is genuine; LSN 2 has a leaf moved to another page.
    fixture.replace(&relabel_second_commit(&fixture, &writer, 1));
    let storage = Arc::new(FjallStorage::open_temporary().unwrap());
    let reader = fixture.runtime(storage, false);
    let volume = reader
        .volume_open(None, None, Some(fixture.log.clone()))
        .unwrap();
    assert!(reader.volume_pull(volume.vid.clone()).is_err());

    // Now the remote offers both commits without their bindings.
    let strip = |commit: Commit| {
        commit
            .with_leaf_hashes(LeafHashIndex::default())
            .with_leaf_hashes_required(false)
    };
    fixture.replace(&strip(first));
    fixture.replace(&strip(second));
    let result = reader.volume_pull(volume.vid);
    assert!(
        matches!(
            result,
            Err(GraftErr::Logical(LogicalErr::MissingLeafHashes { .. }))
        ),
        "{result:?}"
    );
}

/// A volume opened before its remote log had commits has no sync point. If
/// another volume in the same store fetches that log first, the push is
/// refused as diverged instead of tripping an assertion.
#[test]
fn first_push_after_log_was_fetched_elsewhere_reports_divergence() {
    let fixture = Fixture::new();
    let storage = Arc::new(FjallStorage::open_temporary().unwrap());
    let runtime = fixture.runtime(storage, false);
    let late = runtime
        .volume_open(None, None, Some(fixture.log.clone()))
        .unwrap();

    let (other, volume) = fixture.peer(false);
    Fixture::push_page(&other, &volume, 0x11);
    runtime.fetch_log(fixture.log.clone(), None, None).unwrap();

    let mut writer = runtime.volume_writer(late.vid.clone()).unwrap();
    writer
        .write_page(PageIdx::FIRST, Page::test_filled(0x22))
        .unwrap();
    writer.commit().unwrap();
    let result = runtime.volume_push(late.vid);
    assert!(
        matches!(
            result,
            Err(GraftErr::Logical(LogicalErr::VolumeDiverged(_)))
        ),
        "{result:?}"
    );
}

/// As above, but the fetch fails while reading a later commit, before
/// anything reaches storage.
#[test]
fn fetch_failing_on_a_malformed_commit_keeps_the_verified_boundary() {
    use graft::core::commit::SegmentIdx;
    let fixture = Fixture::new();
    let (writer, volume) = fixture.peer(false);
    push_pages(&writer, &volume, &[(1, 0x11), (2, 0x12)]);
    push_pages(&writer, &volume, &[(2, 0x22)]);
    let first = writer
        .get_commit(&fixture.log, LSN::FIRST)
        .unwrap()
        .unwrap();
    let second = writer
        .get_commit(&fixture.log, LSN::FIRST.next())
        .unwrap()
        .unwrap();

    // LSN 2 loses its frame index, which makes it structurally invalid.
    let seg = second.segment_idx().unwrap();
    fixture.replace(&second.clone().with_segment_idx(Some(SegmentIdx::new(
        seg.sid().clone(),
        seg.pageset().clone(),
    ))));
    let storage = Arc::new(FjallStorage::open_temporary().unwrap());
    let reader = fixture.runtime(storage, false);
    let volume = reader
        .volume_open(None, None, Some(fixture.log.clone()))
        .unwrap();
    assert!(reader.volume_pull(volume.vid.clone()).is_err());

    let strip = |commit: Commit| {
        commit
            .with_leaf_hashes(LeafHashIndex::default())
            .with_leaf_hashes_required(false)
    };
    fixture.replace(&strip(first));
    fixture.replace(&strip(second));
    let result = reader.volume_pull(volume.vid);
    assert!(
        matches!(
            result,
            Err(GraftErr::Logical(LogicalErr::MissingLeafHashes { .. }))
        ),
        "{result:?}"
    );
}

/// Checking out a volume's own unpushed local log works in strict mode:
/// local writes have no remote binding to require.
#[test]
fn strict_checkout_of_unpushed_local_log() {
    use graft::core::logref::LogRef;
    let fixture = Fixture::new();
    let (runtime, volume) = fixture.peer(true);
    let mut writer = runtime.volume_writer(volume.vid.clone()).unwrap();
    writer
        .write_page(PageIdx::FIRST, Page::test_filled(0x11))
        .unwrap();
    writer.commit().unwrap();
    let fork = runtime
        .volume_from_logref(LogRef::new(volume.local.clone(), LSN::FIRST))
        .unwrap()
        .expect("the local commit exists");
    let reader = runtime.volume_reader(fork.vid).unwrap();
    assert_eq!(
        reader.read_page(PageIdx::FIRST).unwrap(),
        Page::test_filled(0x11)
    );
}
