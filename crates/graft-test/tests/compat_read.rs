use std::{fs, path::Path, sync::Arc};

use graft::{
    core::{LogId, PageCount, page::Page},
    lsn, pageidx,
    remote::RemoteConfig,
    volume_reader::VolumeRead,
    volume_writer::VolumeWrite,
};
use graft_test::GraftTestRuntime;

fn copy_tree(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let target = dst.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

#[test]
fn read_upstream_data_from_fs_remote() {
    graft_test::ensure_test_env();
    // Written with origin/main at 7f15e461. Three pushes: write pages
    // AA/BB/CC, overwrite page 2 with DD, then truncate to two pages.
    let dir = tempfile::tempdir().unwrap();
    copy_tree(
        Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/upstream-fs"
        )),
        dir.path(),
    );
    let remote = RemoteConfig::Fs {
        root: dir.path().to_str().unwrap().into(),
    };
    let runtime = GraftTestRuntime::with_remote(Arc::new(remote.build().unwrap()));
    let log: LogId = "74ggbzxuMf-2uAmM7FwXntwW".parse().unwrap();
    runtime.fetch_log(log.clone(), Some(lsn!(1)), None).unwrap();
    let vol = runtime.volume_open(None, None, Some(log.clone())).unwrap();
    let first = runtime.volume_reader(vol.vid.clone()).unwrap();
    assert_eq!(first.page_count(), PageCount::new(3));
    assert_eq!(
        first.read_page(pageidx!(2)).unwrap(),
        Page::test_filled(0xBB)
    );
    assert_eq!(
        first.read_page(pageidx!(3)).unwrap(),
        Page::test_filled(0xCC)
    );

    runtime.volume_pull(vol.vid.clone()).unwrap();
    for lsn in [lsn!(1), lsn!(2), lsn!(3)] {
        let commit = runtime.get_commit(&log, lsn).unwrap().unwrap();
        assert!(commit.leaf_hashes.is_empty() && !commit.leaf_hashes_required);
    }
    let reader = runtime.volume_reader(vol.vid.clone()).unwrap();
    runtime.snapshot_hydrate(reader.snapshot().clone()).unwrap();
    runtime
        .verify_snapshot_commit_hashes(reader.snapshot())
        .unwrap();
    assert_eq!(reader.page_count(), PageCount::new(2));
    assert_eq!(
        reader.read_page(pageidx!(1)).unwrap(),
        Page::test_filled(0xAA)
    );
    assert_eq!(
        reader.read_page(pageidx!(2)).unwrap(),
        Page::test_filled(0xDD)
    );
    assert_eq!(
        runtime.volume_get(&vol.vid).unwrap().leaf_hash_min_lsn,
        None
    );

    let mut writer = runtime.volume_writer(vol.vid.clone()).unwrap();
    writer
        .write_page(pageidx!(2), Page::test_filled(0xEE))
        .unwrap();
    writer.commit().unwrap();
    runtime.volume_push(vol.vid.clone()).unwrap();
    assert_eq!(
        runtime.volume_get(&vol.vid).unwrap().leaf_hash_min_lsn,
        Some(lsn!(4))
    );

    let peer = runtime.spawn_peer();
    let vol = peer.volume_open(None, None, Some(log)).unwrap();
    peer.volume_pull(vol.vid.clone()).unwrap();
    assert_eq!(
        peer.volume_get(&vol.vid).unwrap().leaf_hash_min_lsn,
        Some(lsn!(4))
    );
    let reader = peer.volume_reader(vol.vid).unwrap();
    peer.snapshot_hydrate(reader.snapshot().clone()).unwrap();
    peer.verify_snapshot_commit_hashes(reader.snapshot())
        .unwrap();
    assert_eq!(
        reader.read_page(pageidx!(1)).unwrap(),
        Page::test_filled(0xAA)
    );
    assert_eq!(
        reader.read_page(pageidx!(2)).unwrap(),
        Page::test_filled(0xEE)
    );
    peer.shutdown().unwrap();
    runtime.shutdown().unwrap();
}
