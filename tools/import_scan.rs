use std::env;
use std::path::PathBuf;

use library::{Library, LibraryRoot};
use tracing_subscriber::EnvFilter;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let mut args = env::args_os().skip(1);
    let music_root = args
        .next()
        .or_else(|| env::var_os("MUSIC_ROOT"))
        .map(PathBuf::from)
        .ok_or("MUSIC_ROOT not set and no path argument")?;
    let index_path = args
        .next()
        .or_else(|| env::var_os("INDEX_PATH"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("data/library.redb"));

    let index_exists = index_path.exists();
    let roots = vec![LibraryRoot::new(String::new(), music_root)];
    let (library, _) = Library::load_or_scan(roots, index_path)?;
    let stats = if index_exists { library.rescan()? } else { library.stats()? };

    println!("Indexed: {} artists, {} albums, {} tracks", stats.artists, stats.albums, stats.tracks);

    Ok(())
}
