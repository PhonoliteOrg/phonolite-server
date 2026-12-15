use super::*;

#[tokio::test]
async fn staged_upload_enforces_the_total_limit_across_chunks() {
    let scratch = archive::Scratch::new().unwrap();
    let chunks = [b"abc".as_slice(), b"def".as_slice()].map(|bytes| Ok::<_, std::io::Error>(bytes::Bytes::copy_from_slice(bytes)));
    let response = stage_upload(Body::from_stream(futures_util::stream::iter(chunks)), &scratch, 5)
        .await
        .unwrap_err();

    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert!(std::fs::metadata(scratch.path("upload.phonolite")).unwrap().len() <= 3);
    let scratch = archive::Scratch::new().unwrap();
    let mut file = stage_upload(Body::from("abcdef"), &scratch, 6).await.unwrap();
    use std::io::{Seek, SeekFrom};

    file.seek(SeekFrom::Start(0)).unwrap();
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"abcdef");
}

#[tokio::test]
async fn dropping_a_download_cleans_its_temporary_archive() {
    let exported = archive::export(
        vec![CatalogBackup::default()],
        Path::new("."),
        archive::Limits::from_config(&crate::config::ServerConfig::default()).unwrap(),
    )
    .unwrap();
    let path = exported.scratch.path("export.phonolite");
    let reader = Download {
        file: tokio::fs::File::from_std(exported.file),
        _scratch: Arc::new(exported.scratch),
    };
    let body = Body::from_stream(ReaderStream::new(reader));
    assert!(path.exists());
    drop(body);
    assert!(!path.exists());
}

#[test]
fn artwork_restore_is_idempotent_and_never_overwrites_conflicting_files() {
    let root = std::env::temp_dir().join(format!("phonolite-backup-assets-{}", uuid::Uuid::new_v4()));
    let images = BTreeMap::from([("restored/image.png".to_string(), b"image".to_vec())]);
    write_assets(&root, &images).unwrap();
    write_assets(&root, &images).unwrap();
    let reference = images.keys().next().unwrap();
    let path = root.join(reference);
    assert_eq!(std::fs::read(&path).unwrap(), b"image");
    std::fs::write(&path, b"wrong").unwrap();
    assert!(write_assets(&root, &images).unwrap_err().contains("integrity"));
    assert_eq!(std::fs::read(&path).unwrap(), b"wrong");
    std::fs::remove_dir_all(root).unwrap();
}
