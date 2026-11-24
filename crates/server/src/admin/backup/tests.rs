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

fn fixture() -> BackupFile {
    BackupFile {
        format_version: 1,
        created_at: 123,
        server_version: "test".into(),
        catalogs: vec![CatalogBackup::default()],
        assets: BTreeMap::new(),
    }
}

#[test]
fn compressed_archive_roundtrip_validates_version_integrity_and_truncation() {
    let file = fixture();
    let bytes = encode(&file).unwrap();
    let decoded = decode(&bytes).unwrap();
    assert_eq!(decoded.created_at, 123);
    assert_eq!(decoded.catalogs.len(), 1);
    let mut corrupt = bytes.clone();
    *corrupt.last_mut().unwrap() ^= 1;
    assert!(decode(&corrupt).unwrap_err().contains("integrity"));
    for end in [0, MAGIC.len(), bytes.len() - 1] {
        assert!(decode(&bytes[..end]).is_err());
    }

    let mut future = fixture();
    future.format_version = 2;
    assert!(decode(&encode(&future).unwrap()).unwrap_err().contains("version"));
}

#[test]
fn decompression_stops_at_its_expanded_limit_and_rejects_concatenated_streams() {
    let bytes = encode(&fixture()).unwrap();
    assert!(decode_with_limit(&bytes, 12).unwrap_err().contains("Expanded"));
    let offset = MAGIC.len() + 32;
    let mut concatenated = bytes[offset..].to_vec();
    concatenated.extend_from_slice(&bytes[offset..]);
    let mut archive = MAGIC.to_vec();
    archive.extend_from_slice(blake3::hash(&concatenated).as_bytes());
    archive.extend_from_slice(&concatenated);
    assert!(decode(&archive).unwrap_err().contains("Unexpected data"));
}

#[test]
fn artwork_is_content_addressed_and_missing_images_become_missing_fields() {
    let mut file = fixture();
    file.catalogs[0].artists.push(common::Artist {
        id: "saved".into(),
        name: "Artist".into(),
        genres: vec![],
        summary: None,
        logo_ref: Some("logos/old.png".into()),
        banner_ref: Some("banners/missing.jpg".into()),
    });
    file.assets.insert("logos/old.png".into(), STANDARD.encode(b"image bytes"));
    let images = prepare_assets(&mut file).unwrap();
    let reference = file.catalogs[0].artists[0].logo_ref.clone().unwrap();
    assert!(reference.starts_with("restored/"));
    assert_eq!(images[&reference], b"image bytes");
    assert!(file.catalogs[0].artists[0].banner_ref.is_none());
    // Re-exported restored images do not acquire another directory prefix.
    let mut again = fixture();
    again.catalogs = file.catalogs;
    again.assets.insert(reference.clone(), STANDARD.encode(b"image bytes"));
    assert_eq!(prepare_assets(&mut again).unwrap(), images);
}

#[test]
fn artwork_paths_and_encodings_are_validated_before_any_write() {
    for path in [
        "../escape.png",
        "/escape.png",
        "C:/escape.png",
        "logos\\escape.png",
        "logos/../../escape.png",
        "logos/payload.svg",
    ] {
        let mut file = fixture();
        file.assets.insert(path.into(), STANDARD.encode(b"image"));
        assert!(prepare_assets(&mut file).is_err(), "{path}");
    }

    let mut file = fixture();
    file.assets.insert("logos/image.png".into(), "not base64!".into());
    assert!(prepare_assets(&mut file).is_err());
}

#[test]
fn artwork_restore_is_idempotent_and_never_overwrites_conflicting_files() {
    let root = std::env::temp_dir().join(format!("phonolite-backup-assets-{}", uuid::Uuid::new_v4()));
    let mut file = fixture();
    file.assets.insert("logos/image.png".into(), STANDARD.encode(b"image"));
    let images = prepare_assets(&mut file).unwrap();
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
