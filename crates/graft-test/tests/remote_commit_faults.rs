use std::panic::{AssertUnwindSafe, catch_unwind};

use graft::{
    core::{LogId, PageIdx, page::Page},
    volume_reader::VolumeRead,
    volume_writer::VolumeWrite,
};
use graft_test::{
    GraftTestRuntime,
    workload::{Env, bank_setup, bank_tx, bank_validate},
};

#[test]
fn test_skip_segment_cache() {
    let _fault_lock = graft_test::fault_lock();
    graft_test::ensure_test_env();

    let runtime = GraftTestRuntime::with_memory_remote();

    // setup RemoteCommit faults
    let fault = precept::fault::get_fault_by_name("RemoteCommit: skipping segment cache").unwrap();
    fault.set_pending(1);
    let fault = precept::fault::get_fault_by_name("RemoteCommit: before commit").unwrap();
    fault.set_pending(1);

    // write to a volume and push
    let vid = runtime.volume_open(None, None, None).unwrap().vid;
    let mut writer = runtime.volume_writer(vid.clone()).unwrap();
    writer
        .write_page(PageIdx::FIRST, Page::test_filled(123))
        .unwrap();
    writer.commit().unwrap();

    // push should panic right before commit
    let err = catch_unwind(AssertUnwindSafe(|| runtime.volume_push(vid.clone())))
        .expect_err("expected volume_push to panic");
    tracing::info!("caught panic as expected: {:?}", err);

    // read the volume to make sure our page is still there
    let reader = runtime.volume_reader(vid.clone()).unwrap();
    let page = reader.read_page(PageIdx::FIRST).unwrap();
    assert_eq!(page, Page::test_filled(123));

    // a subsequent push should succeed
    runtime.volume_push(vid.clone()).unwrap();
    let remote = runtime.volume_get(&vid).unwrap().remote;

    // make sure we can pull the page to a peer
    let peer = runtime.spawn_peer();
    let vid2 = peer.volume_open(None, None, Some(remote)).unwrap().vid;
    peer.volume_pull(vid2.clone()).unwrap();

    let reader = peer.volume_reader(vid2.clone()).unwrap();
    let page = reader.read_page(PageIdx::FIRST).unwrap();
    assert_eq!(page, Page::test_filled(123));
}

#[test]
fn test_bank_balance_skip_seg_cache() {
    let _fault_lock = graft_test::fault_lock();
    graft_test::ensure_test_env();
    let mut runtime = GraftTestRuntime::with_memory_remote();

    // setup the main tag
    let log = LogId::random();
    let volume = runtime.volume_open(None, None, Some(log.clone())).unwrap();
    runtime.tag_replace("main", volume.vid.clone()).unwrap();

    // create test env
    let sqlite = runtime.open_sqlite("main", None).into();
    let rng = rand::rng();
    let mut env = Env {
        cid: "client".to_string(),
        rng,
        runtime: runtime.clone(),
        vid: volume.vid,
        log,
        sqlite,
    };

    // Run bank_setup -> bank_tx -> bank_validate
    bank_setup(&mut env).unwrap();
    bank_tx(&mut env).unwrap();
    bank_validate(&mut env).unwrap();

    // cause segment cache to be skipped
    let fault = precept::fault::get_fault_by_name("RemoteCommit: skipping segment cache").unwrap();
    fault.set_pending(1);

    bank_tx(&mut env).unwrap();
    bank_validate(&mut env).unwrap();
}

#[test]
fn test_crash_after_commit_recovery() {
    let _fault_lock = graft_test::fault_lock();
    graft_test::ensure_test_env();

    let mut runtime = GraftTestRuntime::with_memory_remote();

    // setup the main tag
    let log = LogId::random();
    let volume = runtime.volume_open(None, None, Some(log.clone())).unwrap();
    runtime.tag_replace("main", volume.vid.clone()).unwrap();

    // create test env
    let sqlite = runtime.open_sqlite("main", None).into();
    let rng = rand::rng();
    let mut env = Env {
        cid: "client".to_string(),
        rng,
        runtime: runtime.clone(),
        vid: volume.vid.clone(),
        log: log.clone(),
        sqlite,
    };

    // Run bank_setup (faults disabled)
    bank_setup(&mut env).unwrap();
    bank_validate(&mut env).unwrap();

    // Do a first round of bank_tx (faults disabled) to establish some baseline transactions
    bank_tx(&mut env).unwrap();
    bank_validate(&mut env).unwrap();

    // cause a crash right after we commit to the remote but before we handle the commit
    let after_commit_fault =
        precept::fault::get_fault_by_name("RemoteCommit: after commit").unwrap();
    after_commit_fault.set_pending(1);

    // This bank_tx should panic during its push due to the fault
    let err = catch_unwind(AssertUnwindSafe(|| bank_tx(&mut env)))
        .expect_err("expected bank_tx to panic during push");
    tracing::info!("caught panic as expected: {:?}", err);

    // The push failed. but the local state should be fine
    bank_validate(&mut env).unwrap();

    // Now retry the push which should recover from the aborted push and re-use the remote commit
    runtime.volume_push(env.vid.clone()).unwrap();

    // final validate should be ok
    bank_validate(&mut env).unwrap();
}

#[test]
fn retry_after_segment_upload_uses_fresh_segment() {
    let _fault_lock = graft_test::fault_lock();
    use graft::{core::lsn::LSN, remote::RemoteConfig};
    use std::{fs, sync::Arc};
    graft_test::ensure_test_env();
    let dir = tempfile::tempdir().unwrap();
    let remote = RemoteConfig::Fs {
        root: dir.path().to_str().unwrap().to_owned(),
    }
    .build()
    .unwrap();
    let runtime = GraftTestRuntime::with_remote(Arc::new(remote));
    let volume = runtime.volume_open(None, None, None).unwrap();
    let mut writer = runtime.volume_writer(volume.vid.clone()).unwrap();
    writer
        .write_page(PageIdx::FIRST, Page::test_filled(8))
        .unwrap();
    writer.commit().unwrap();

    precept::fault::get_fault_by_name("RemoteCommit: before commit")
        .unwrap()
        .set_pending(1);
    assert!(catch_unwind(AssertUnwindSafe(|| runtime.volume_push(volume.vid.clone()))).is_err());
    let segments = dir.path().join("segments");
    let orphans: Vec<_> = fs::read_dir(&segments)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(orphans.len(), 1);
    let bytes = fs::read(&orphans[0]).unwrap();
    assert!(!bytes.is_empty());

    runtime.volume_push(volume.vid).unwrap();
    let commit = runtime
        .get_commit(&volume.remote, LSN::FIRST)
        .unwrap()
        .unwrap();
    let live = segments.join(commit.segment_id().unwrap().serialize());
    assert_ne!(live, orphans[0]);
    assert_eq!(fs::read(live).unwrap(), bytes);
    assert_eq!(fs::read(&orphans[0]).unwrap(), bytes);
}

/// An interrupted push must not be recovered as successful when the remote
/// commit at the pending LSN carries the pending commit hash but places its
/// leaf at a different page index.
#[test]
fn recovery_rejects_relabelled_commit_with_pending_hash() {
    let _fault_lock = graft_test::fault_lock();
    use graft::{
        GraftErr, LogicalErr,
        core::{LeafHashIndex, commit::SegmentIdx, lsn::LSN, pageset::PageSet},
    };
    graft_test::ensure_test_env();
    let runtime = GraftTestRuntime::with_memory_remote();
    let volume = runtime.volume_open(None, None, None).unwrap();
    let write = |pages: &[(u32, u8)]| {
        let mut writer = runtime.volume_writer(volume.vid.clone()).unwrap();
        for (idx, fill) in pages {
            writer
                .write_page(PageIdx::try_new(*idx).unwrap(), Page::test_filled(*fill))
                .unwrap();
        }
        writer.commit().unwrap();
    };
    write(&[(1, 0x11), (2, 0x12)]);
    runtime.volume_push(volume.vid.clone()).unwrap();

    // Crash after the remote accepted LSN 2 but before it was recorded locally.
    write(&[(2, 0x22)]);
    precept::fault::get_fault_by_name("RemoteCommit: after commit")
        .unwrap()
        .set_pending(1);
    assert!(catch_unwind(AssertUnwindSafe(|| runtime.volume_push(volume.vid.clone()))).is_err());
    let pending = runtime
        .volume_get(&volume.vid)
        .unwrap()
        .pending_commit
        .expect("the push should be pending");
    let lsn2 = LSN::FIRST.next();
    assert_eq!(pending.commit, lsn2);

    // Move the leaf for page 2 to page 1, keeping the commit hash.
    let tokio = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let genuine = tokio
        .block_on(runtime.remote().get_commit(&volume.remote, lsn2))
        .unwrap()
        .unwrap();
    assert_eq!(genuine.commit_hash.as_ref(), Some(&pending.commit_hash));
    let (_, leaf) = genuine.leaf_hashes.iter().next().unwrap();
    let seg = genuine.segment_idx().unwrap();
    let relabelled = genuine
        .clone()
        .with_segment_idx(Some(
            SegmentIdx::new(
                seg.sid().clone(),
                PageSet::from_range(PageIdx::FIRST..=PageIdx::FIRST),
            )
            // Keep the frame index consistent with the moved page, so the
            // commit is structurally valid and only its binding is wrong.
            .with_frames(
                seg.frames
                    .iter()
                    .map(|frame| {
                        graft::core::commit::SegmentFrameIdx::new(
                            frame.frame_size(),
                            PageIdx::FIRST,
                        )
                    })
                    .collect(),
            ),
        ))
        .with_leaf_hashes(LeafHashIndex::new(&[(PageIdx::FIRST, leaf)]));
    tokio
        .block_on(runtime.remote().testonly_replace_commit(&relabelled))
        .unwrap();

    let result = runtime.volume_push(volume.vid.clone());
    assert!(
        matches!(result, Err(GraftErr::Logical(LogicalErr::CommitHashMismatch { lsn, .. })) if lsn == lsn2),
        "{result:?}"
    );
    assert!(runtime.get_commit(&volume.remote, lsn2).unwrap().is_none());
    assert_eq!(
        runtime.volume_get(&volume.vid).unwrap().pending_commit,
        Some(pending)
    );
}

/// On a first push there is no boundary yet, so a leafless replacement at
/// LSN 1 passes fetch as legacy. Recovery must not accept it on the strength
/// of the pending hash alone.
#[test]
fn first_push_recovery_rejects_stripped_commit() {
    let _fault_lock = graft_test::fault_lock();
    use graft::{GraftErr, LogicalErr, core::lsn::LSN};
    graft_test::ensure_test_env();
    let runtime = GraftTestRuntime::with_memory_remote();
    let volume = runtime.volume_open(None, None, None).unwrap();
    let mut writer = runtime.volume_writer(volume.vid.clone()).unwrap();
    writer
        .write_page(PageIdx::FIRST, Page::test_filled(0x11))
        .unwrap();
    writer.commit().unwrap();

    precept::fault::get_fault_by_name("RemoteCommit: after commit")
        .unwrap()
        .set_pending(1);
    assert!(catch_unwind(AssertUnwindSafe(|| runtime.volume_push(volume.vid.clone()))).is_err());
    let pending = runtime
        .volume_get(&volume.vid)
        .unwrap()
        .pending_commit
        .expect("the push should be pending");

    let tokio = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let genuine = tokio
        .block_on(runtime.remote().get_commit(&volume.remote, LSN::FIRST))
        .unwrap()
        .unwrap();
    assert_eq!(genuine.commit_hash.as_ref(), Some(&pending.commit_hash));
    let stripped = genuine
        .with_leaf_hashes(Default::default())
        .with_leaf_hashes_required(false);
    tokio
        .block_on(runtime.remote().testonly_replace_commit(&stripped))
        .unwrap();

    let result = runtime.volume_push(volume.vid.clone());
    assert!(
        matches!(
            result,
            Err(GraftErr::Logical(LogicalErr::VolumeDiverged(_)))
        ),
        "{result:?}"
    );
    // The stripped commit was not acknowledged as our push.
    assert_eq!(runtime.volume_get(&volume.vid).unwrap().sync(), None);
}
