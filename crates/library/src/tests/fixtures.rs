use super::*;

pub(super) fn seed_cached_local_tags(library: &Library, path: &std::path::Path, title: &str, artist: &str, year: i32, source: &[u8]) {
    let tags = metadata::TagInfo {
        album: Some(title.into()),
        album_artist: Some(artist.into()),
        year: Some(year),
        title: Some("Song".into()),
        ..Default::default()
    };
    seed_cached_tags(library, path, tags, source);
}

pub(super) fn seed_cached_tags(library: &Library, path: &std::path::Path, tags: metadata::TagInfo, source: &[u8]) {
    // Supply parsed tags and an updated fingerprint without depending on an
    // audio encoder or network services in catalog attribution tests.
    fs::write(path, source).unwrap();
    let metadata = fs::metadata(path).unwrap();
    let bytes = bincode::serialize(&(metadata.len(), metadata.modified().ok(), tags)).unwrap();
    let db = library.db();
    let write = db.begin_write().unwrap();

    {
        let mut table = write.open_table(redb::TableDefinition::<&str, &[u8]>::new("file_tags_v5")).unwrap();
        table.insert(path.to_string_lossy().as_ref(), bytes.as_slice()).unwrap();
    }

    write.commit().unwrap();
}

pub(super) fn tagged_flac(comments: &[&str]) -> Vec<u8> {
    let mut bytes = b"fLaC".to_vec();
    bytes.extend_from_slice(&[0, 0, 0, 34]);
    let mut stream_info = [0u8; 34];
    stream_info[..4].copy_from_slice(&[0x10, 0, 0x10, 0]);
    let properties = (44_100u64 << 44) | (1u64 << 41) | (15u64 << 36) | 44_100;
    stream_info[10..18].copy_from_slice(&properties.to_be_bytes());
    bytes.extend_from_slice(&stream_info);
    let vendor = b"Phonolite test";
    let mut vorbis = (vendor.len() as u32).to_le_bytes().to_vec();
    vorbis.extend_from_slice(vendor);
    vorbis.extend_from_slice(&(comments.len() as u32).to_le_bytes());
    for comment in comments {
        vorbis.extend_from_slice(&(comment.len() as u32).to_le_bytes());
        vorbis.extend_from_slice(comment.as_bytes());
    }

    let length = (vorbis.len() as u32).to_be_bytes();
    bytes.extend_from_slice(&[0x84, length[1], length[2], length[3]]);
    bytes.extend_from_slice(&vorbis);
    bytes
}

pub(super) fn prince_provider_credits() -> [ArtistCredit; 2] {
    [
        ("070d193a-845c-479f-980e-bef15710653e", "Prince", "Prince", " and "),
        ("4c8ead39-b9df-4c56-a27c-51bc049cfd48", "The Revolution", "the Revolution", ""),
    ]
    .map(|(id, name, credited_name, join_phrase)| ArtistCredit {
        artist_id: id.into(),
        name: name.into(),
        credited_name: credited_name.into(),
        role: "album_artist".into(),
        join_phrase: join_phrase.into(),
        source: "musicbrainz".into(),
    })
}

pub(super) struct TestWorkspace {
    root: PathBuf,
}

impl TestWorkspace {
    pub(super) fn new(label: &str) -> Self {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("phonolite-library-{label}-{}-{nonce}", std::process::id()));
        fs::create_dir_all(&root).unwrap();

        Self { root }
    }

    pub(super) fn write_audio(&self, relpath: &str) {
        let path = self.path(relpath);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }

        fs::write(path, b"not really audio").unwrap();
    }

    pub(super) fn load_library(&self, roots: &[(&str, &str)]) -> Library {
        let roots = roots
            .iter()
            .map(|(id, relpath)| LibraryRoot::new((*id).to_string(), self.path(relpath)))
            .collect::<Vec<_>>();
        let db_path = self.path("library.redb");
        Library::load_or_scan(roots, db_path).unwrap().0
    }

    pub(super) fn path(&self, relpath: &str) -> PathBuf {
        let mut path = self.root.clone();
        for part in relpath.split('/') {
            path.push(part);
        }

        path
    }
}

impl Drop for TestWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}
