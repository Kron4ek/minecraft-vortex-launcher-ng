// HTTP downloading with progress reporting, retries and optional
// multithreading — mirroring the PureBasic `downloadFiles` procedure.
use std::fs;
use std::io::Read;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::mc::DownloadEntry;
use crate::utils;

/// Progress state shared between the download worker thread(s) and the UI.
#[derive(Default, Clone)]
pub struct DownloadProgress {
    pub total: usize,
    pub done: usize,
    pub failed: usize,
    pub finished: bool,
    pub message: String,
}

pub type ProgressArc = Arc<Mutex<DownloadProgress>>;

/// HTTP client with a bounded timeout, so a stalled connection cannot hang
/// a download worker (or a GUI thread calling `http_get`) forever.
fn client() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .unwrap_or_else(|_| reqwest::blocking::Client::new())
}

/// Returns true if the file already exists and matches the expected size and
/// (when known) SHA1 digest. Used to skip files that are already present and
/// intact; a size or hash mismatch means it must be fetched again.
fn file_is_valid(entry: &DownloadEntry) -> bool {
    let path = Path::new(&entry.path);
    if !path.exists() {
        return false;
    }
    // Size must match when known (cheap pre-check before hashing).
    if entry.size > 0 && utils::file_size(path) != entry.size {
        return false;
    }
    // Hash must match when known.
    if !entry.hash.is_empty() && utils::sha1_hex(path) != entry.hash {
        return false;
    }
    true
}

/// Mark a file executable (POSIX). No-op on Windows, where executability is
/// encoded in the file extension instead.
#[cfg(unix)]
fn set_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = fs::metadata(path) {
        let mut perms = meta.permissions();
        perms.set_mode(meta.permissions().mode() | 0o755);
        let _ = fs::set_permissions(path, perms);
    }
}

#[cfg(not(unix))]
fn set_executable(_path: &Path) {}

/// Recursively copy a directory tree. Used when a runtime manifest `link`
/// points at a directory (e.g. jre-legacy's `man/ja` -> `man/ja_JP.UTF-8`).
fn copy_dir_all(src: &Path, dest: &Path) -> Result<(), String> {
    fs::create_dir_all(dest).map_err(|e| format!("creating {}: {}", dest.display(), e))?;
    for entry in
        fs::read_dir(src).map_err(|e| format!("reading {}: {}", src.display(), e))?
    {
        let entry = entry.map_err(|e| e.to_string())?;
        let file_type = entry.file_type().map_err(|e| e.to_string())?;
        let target = dest.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_all(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), &target)
                .map_err(|e| format!("copying {} to {}: {}", entry.path().display(), target.display(), e))?;
        }
    }
    Ok(())
}

/// Copy `src` to `dest`, optionally marking the copy executable. Used for
/// runtime manifest `link` entries, which duplicate another runtime file or
/// directory.
fn copy_file(src: &Path, dest: &Path, executable: bool) -> Result<(), String> {
    utils::ensure_parent(dest);
    if src.is_dir() {
        // Link points at a directory: copy the whole tree.
        copy_dir_all(src, dest)?;
    } else {
        fs::copy(src, dest)
            .map_err(|e| format!("copy from {} failed: {}", src.display(), e))?;
    }
    if executable && !src.is_dir() {
        set_executable(dest);
    }
    Ok(())
}

/// Download a single entry to disk, creating parent dirs. Returns `Ok(())` on
/// success or `Err(reason)` describing the failure (network error, bad HTTP
/// status, SHA1 mismatch, ...).
///
/// When `force` is true the file is re-downloaded even if it already exists
/// (used by "Redownload all files"). After downloading, the file's SHA1 is
/// verified against `entry.hash` when a hash is known; a mismatch is reported
/// as a failure so the caller retries.
///
/// Two special entry kinds are handled here:
///  * `copy_from` non-empty: duplicate that local path instead of fetching
///    (runtime manifest links). The copy happens after the network phase.
///  * `lzma_hash` non-empty: the payload at `url` is an LZMA stream; its
///    SHA1 is checked first, then it is decompressed, and the decompressed
///    bytes are checked against `hash`/`size` before being written.
fn download_one(
    client: &reqwest::blocking::Client,
    entry: &DownloadEntry,
    force: bool,
) -> Result<(), String> {
    let dest = Path::new(&entry.path);
    utils::ensure_parent(dest);

    // Skip if already present and valid, unless we are forcing a redownload.
    if !force && file_is_valid(entry) {
        return Ok(());
    }

    // Link entries: duplicate the already-downloaded file they point at.
    if !entry.copy_from.is_empty() {
        return copy_file(Path::new(&entry.copy_from), dest, entry.executable);
    }

    // Directory entries (no URL and no copy source): just ensure the
    // directory exists. Without "Redownload all files" they are filtered out
    // beforehand, but a forced redownload still passes them through here,
    // so they must not reach the HTTP client with an empty URL.
    if entry.url.is_empty() {
        if dest.is_dir() || fs::create_dir_all(dest).is_ok() {
            return Ok(());
        }
        return Err(format!("failed to create directory {}", entry.path));
    }

    let mut res = match client.get(&entry.url).send() {
        Ok(r) => r,
        Err(e) => return Err(format!("request failed: {}", e)),
    };
    if !res.status().is_success() {
        return Err(format!("HTTP {}", res.status()));
    }

    let mut buf = Vec::new();
    if res.read_to_end(&mut buf).is_err() {
        return Err("failed to read the response body".to_string());
    }

    // LZMA-wrapped payload (Java runtime files): verify the compressed
    // stream, decompress it, and sanity-check the decompressed size.
    let data = if entry.lzma_hash.is_empty() {
        buf
    } else {
        if utils::sha1_hex_bytes(&buf) != entry.lzma_hash {
            return Err("SHA1 mismatch (compressed payload)".to_string());
        }
        let mut out = Vec::new();
        if lzma_rs::lzma_decompress(&mut buf.as_slice(), &mut out).is_err() {
            return Err("LZMA decompression failed".to_string());
        }
        if entry.size > 0 && out.len() as i64 != entry.size {
            return Err(format!(
                "decompressed size mismatch: got {} expected {}",
                out.len(),
                entry.size
            ));
        }
        out
    };

    if fs::write(dest, &data).is_err() {
        return Err("failed to write the file".to_string());
    }

    // Size must match when known (the LZMA branch checks the decompressed
    // size already; this covers plain downloads whose hash is unknown).
    if entry.size > 0 && utils::file_size(dest) != entry.size {
        return Err(format!(
            "size mismatch: got {} expected {}",
            utils::file_size(dest),
            entry.size
        ));
    }

    // Verify integrity against the expected SHA1 (when the source provides one).
    if !entry.hash.is_empty() && utils::sha1_hex(dest) != entry.hash {
        return Err("SHA1 mismatch".to_string());
    }

    if entry.executable {
        set_executable(dest);
    }
    Ok(())
}

/// Try `download_one` up to 5 times, sleeping between attempts. On success
/// returns `Ok(())`; otherwise returns the last failure reason.
fn download_one_with_retries(
    client: &reqwest::blocking::Client,
    entry: &DownloadEntry,
    force: bool,
) -> Result<(), String> {
    let mut last_err = String::new();
    for attempt in 0..5 {
        match download_one(client, entry, force) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = e;
                if attempt < 4 {
                    std::thread::sleep(Duration::from_millis(300));
                }
            }
        }
    }
    Err(last_err)
}

/// Synchronously download a list of entries (used for "download missing libs"
/// on game start). No progress UI; failures are printed to stderr.
pub fn download_entries_sync(entries: &[DownloadEntry]) {
    let client = client();
    for entry in entries {
        // force=false: only fetch libraries that are actually missing.
        if let Err(reason) = download_one_with_retries(&client, entry, false) {
            eprintln!("Failed to download {}: {}", entry.path, reason);
        }
    }
}

/// Download the given entries, updating `progress`. Uses up to `threads`
/// parallel workers. `download_all` forces re-downloading even if the file
/// already exists with the correct size.
///
/// Entries with a non-empty `copy_from` are local copies (runtime manifest
/// links); they are applied AFTER the network phase, because their source
/// files may only exist once the downloads have finished.
pub fn download_entries(
    entries: Vec<DownloadEntry>,
    download_all: bool,
    threads: usize,
    progress: ProgressArc,
) {
    let client = client();

    // Split link-type entries (local copies) out of the network phase.
    let (network_entries, copy_entries): (Vec<DownloadEntry>, Vec<DownloadEntry>) =
        entries.into_iter().partition(|e| e.copy_from.is_empty());

    // Filter out files that are already present AND intact (size + hash),
    // unless the user asked to redownload everything.
    let mut pending: Vec<DownloadEntry> = Vec::new();
    let mut pending_copies: Vec<DownloadEntry> = Vec::new();
    let mut skipped = 0usize;
    for entry in network_entries {
        let present = !download_all && file_is_valid(&entry);
        if present {
            skipped += 1;
        } else {
            pending.push(entry);
        }
    }
    for entry in copy_entries {
        let present = !download_all && file_is_valid(&entry);
        if present {
            skipped += 1;
        } else {
            pending_copies.push(entry);
        }
    }

    {
        // `total` counts EVERY file (already-present + pending) while `done`
        // starts at `skipped`, so `total - done` can never underflow.
        let mut p = progress.lock().unwrap_or_else(|e| e.into_inner());
        p.total = pending.len() + pending_copies.len() + skipped;
        p.done = skipped;
        p.failed = 0;
        p.finished = false;
        p.message = String::new();
    }

    let pending_count = pending.len();
    let threads = threads.clamp(1, 64);
    let idx = Arc::new(Mutex::new(0usize));
    let failed = Arc::new(Mutex::new(0u32));

    std::thread::scope(|s| {
        for _ in 0..threads {
            let client = client.clone();
            let idx = idx.clone();
            let failed = failed.clone();
            let progress = progress.clone();
            let pending_ref = &pending;
            s.spawn(move || {
                loop {
                    let i = {
                        let mut g = idx.lock().unwrap_or_else(|e| e.into_inner());
                        if *g >= pending_count {
                            break;
                        }
                        let cur = *g;
                        *g += 1;
                        cur
                    };
                    let entry = &pending_ref[i];

                    // up to 5 attempts per entry. `download_all` forces every
                    // file to be re-fetched even if it is already present.
                    // Files that never succeed are reported on stderr.
                    let result = download_one_with_retries(&client, entry, download_all);

                    let mut p = progress.lock().unwrap_or_else(|e| e.into_inner());
                    p.done += 1;
                    if let Err(err) = result {
                        *failed.lock().unwrap_or_else(|e| e.into_inner()) += 1;
                        p.failed += 1;
                        eprintln!("Failed to download {}: {}", entry.path, err);
                    }
                    p.message = format!("Files remaining: {}", p.total.saturating_sub(p.done));
                }
            });
        }
    });

    // Second phase: apply the link copies now that every file they reference
    // is on disk. These are cheap local copies, so they run serially.
    for entry in &pending_copies {
        let result = download_one_with_retries(&client, entry, download_all);

        let mut p = progress.lock().unwrap_or_else(|e| e.into_inner());
        p.done += 1;
        if let Err(err) = result {
            *failed.lock().unwrap_or_else(|e| e.into_inner()) += 1;
            p.failed += 1;
            eprintln!("Failed to copy {}: {}", entry.path, err);
        }
        p.message = format!("Files remaining: {}", p.total.saturating_sub(p.done));
    }

    let f = *failed.lock().unwrap_or_else(|e| e.into_inner());
    let mut p = progress.lock().unwrap_or_else(|e| e.into_inner());
    p.finished = true;
    p.message = if f > 0 {
        format!("Download failed! {} files left.", f)
    } else {
        "Download complete!".to_string()
    };
}

/// Fetch the raw body of a URL, returning None on failure.
pub fn http_get(url: &str) -> Option<String> {
    let client = client();
    let res = client.get(url).send().ok()?;
    if !res.status().is_success() {
        return None;
    }
    res.text().ok()
}

/// Download a URL to a local path. Returns true on success.
pub fn http_download_to(url: &str, path: &str) -> bool {
    let client = client();
    let mut res = match client.get(url).send() {
        Ok(r) => r,
        Err(_) => return false,
    };
    if !res.status().is_success() {
        return false;
    }
    let dest = Path::new(path);
    utils::ensure_parent(dest);
    let mut buf = Vec::new();
    if res.read_to_end(&mut buf).is_err() {
        return false;
    }
    fs::write(dest, buf).is_ok()
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_copy_file_directory_source() {
        // A runtime manifest link can point at a directory (jre-legacy's
        // man/ja -> man/ja_JP.UTF-8); copying must duplicate the whole tree.
        let dir = std::env::temp_dir().join("vlauncher_copy_test_dir");
        let dest = std::env::temp_dir().join("vlauncher_copy_test_dest");
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&dest);

        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("a.txt"), b"hello").unwrap();
        fs::write(dir.join("sub/b.txt"), b"world").unwrap();

        copy_file(&dir, &dest, false).unwrap();

        assert!(dest.is_dir());
        assert_eq!(fs::read(dest.join("a.txt")).unwrap(), b"hello");
        assert_eq!(fs::read(dest.join("sub/b.txt")).unwrap(), b"world");

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&dest);
    }

    #[test]
    fn test_download_one_rejects_size_mismatch_without_hash() {
        // Serve a 2-byte body from a local HTTP server; the entry claims a
        // size of 5 and no hash, so the size check must catch the truncation.
        use std::io::Write as _;
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nhi",
            );
        });
        let dest = std::env::temp_dir().join("vlauncher_size_mismatch_test.bin");
        let _ = fs::remove_file(&dest);
        let entry = DownloadEntry {
            url: format!("http://127.0.0.1:{port}/file.bin"),
            path: dest.to_string_lossy().to_string(),
            size: 5,
            ..Default::default()
        };
        let result = download_one(&client(), &entry, true);
        server.join().unwrap();
        assert!(result.is_err(), "expected size mismatch error, got {result:?}");
        let _ = fs::remove_file(&dest);
    }

    #[test]
    fn test_download_one_directory_entry() {
        // Directory entries have no URL; they must create the directory
        // instead of failing with an empty-URL request error (which is what
        // happened under "Redownload all files").
        let client = reqwest::blocking::Client::new();
        let dest = std::env::temp_dir().join("vlauncher_dir_entry_test");
        let _ = fs::remove_dir_all(&dest);

        let entry = DownloadEntry {
            path: dest.to_string_lossy().to_string(),
            ..Default::default()
        };
        // force=true: even a forced redownload must succeed for directories.
        download_one(&client, &entry, true).unwrap();
        assert!(dest.is_dir());

        let _ = fs::remove_dir_all(&dest);
    }
}
