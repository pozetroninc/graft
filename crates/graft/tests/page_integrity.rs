#![cfg(feature = "testutil")]

use std::sync::Arc;

use graft::{
    GraftErr, LogicalErr,
    core::{LeafHashIndex, LogId, PageIdx, lsn::LSN, page::Page},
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
