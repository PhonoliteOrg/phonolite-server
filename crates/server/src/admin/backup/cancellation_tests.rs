use super::*;

#[test]
fn cancelled_archive_stops_before_reading_and_restores_worker_context() {
    struct NeverRead;

    impl std::io::Read for NeverRead {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            panic!("cancelled archive performed I/O")
        }
    }

    let shutdown = crate::shutdown::Shutdown::new();
    let scope = BackupCancellation::new(&shutdown);
    shutdown.cancel();
    assert!(std::io::Read::read(&mut ArchiveReader(NeverRead), &mut [0; 8]).is_err());
    assert!(archive::export(
        vec![CatalogBackup::default()],
        Path::new("."),
        archive::Limits::from_config(&crate::config::ServerConfig::default()).unwrap()
    )
    .is_err());
    drop(scope);
    assert!(ensure_archive_running().is_ok());
}

#[test]
fn cancelled_restore_keeps_existing_assets_and_publishes_no_partial_file() {
    let scratch = archive::Scratch::new().unwrap();
    let root = scratch.path("metadata");
    let committed = BTreeMap::from([("restored/old.png".into(), b"committed".to_vec())]);
    write_assets(&root, &committed).unwrap();
    let shutdown = crate::shutdown::Shutdown::new();
    let _scope = BackupCancellation::new(&shutdown);
    shutdown.cancel();
    let incoming = BTreeMap::from([("restored/new.png".into(), vec![7; 128 * 1024])]);
    assert!(write_assets(&root, &incoming).is_err());
    assert_eq!(std::fs::read(root.join("restored/old.png")).unwrap(), b"committed");
    assert!(!root.join("restored/new.png").exists());
    assert!(std::fs::read_dir(root.join("restored"))
        .unwrap()
        .all(|entry| { entry.unwrap().path().extension().and_then(|v| v.to_str()) != Some("part") }));
}
