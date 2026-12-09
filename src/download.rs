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

/// Download a single entry to disk, creating parent dirs. Returns true on OK.
///
/// When `force` is true the file is re-downloaded even if it already exists
/// (used by "Redownload all files"). After downloading, the file's SHA1 is
/// verified against `entry.hash` when a hash is known; a mismatch is reported
/// as a failure so the caller retries.
fn download_one(client: &reqwest::blocking::Client, entry: &DownloadEntry, force: bool) -> bool {
    let dest = Path::new(&entry.path);
    utils::ensure_parent(dest);

    // Skip if already present and valid, unless we are forcing a redownload.
    if !force && file_is_valid(entry) {
        return true;
    }

    let mut res = match client.get(&entry.url).send() {
        Ok(r) => r,
        Err(_) => return false,
    };
    if !res.status().is_success() {
        return false;
    }

    let mut buf = Vec::new();
    if res.read_to_end(&mut buf).is_err() {
        return false;
    }
    if fs::write(dest, &buf).is_err() {
        return false;
    }

    // Verify integrity against the expected SHA1 (when the source provides one).
    if !entry.hash.is_empty() && utils::sha1_hex(dest) != entry.hash {
        return false;
    }
    true
}

/// Synchronously download a list of entries (used for "download missing libs"
/// on game start). No progress UI.
pub fn download_entries_sync(entries: &[DownloadEntry]) {
    let client = reqwest::blocking::Client::new();
    for entry in entries {
        let mut retries = 0;
        loop {
            // force=false: only fetch libraries that are actually missing.
            if download_one(&client, entry, false) {
                break;
            }
            retries += 1;
            if retries >= 5 {
                break;
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    }
}

/// Download the given entries, updating `progress`. Uses up to `threads`
/// parallel workers. `download_all` forces re-downloading even if the file
/// already exists with the correct size.
pub fn download_entries(
    entries: Vec<DownloadEntry>,
    download_all: bool,
    threads: usize,
    progress: ProgressArc,
) {
    let client = reqwest::blocking::Client::new();

    // Filter out files that are already present AND intact (size + hash),
    // unless the user asked to redownload everything.
    let mut pending: Vec<DownloadEntry> = Vec::new();
    let mut skipped = 0usize;
    for entry in entries {
        let present = !download_all && file_is_valid(&entry);
        if present {
            skipped += 1;
        } else {
            pending.push(entry);
        }
    }

    {
        // `total` counts EVERY file (already-present + pending) while `done`
        // starts at `skipped`, so `total - done` can never underflow.
        let mut p = progress.lock().unwrap_or_else(|e| e.into_inner());
        p.total = pending.len() + skipped;
        p.done = skipped;
        p.failed = 0;
        p.finished = false;
        p.message = String::new();
    }

    let pending_count = pending.len();
    let threads = threads.clamp(1, 64).max(1);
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

                    // up to 5 retries per entry. `download_all` forces every
                    // file to be re-fetched even if it is already present.
                    let mut ok = false;
                    let mut retries = 0u32;
                    while retries < 5 {
                        if download_one(&client, entry, download_all) {
                            ok = true;
                            break;
                        }
                        retries += 1;
                        std::thread::sleep(Duration::from_millis(300));
                    }

                    let mut p = progress.lock().unwrap_or_else(|e| e.into_inner());
                    p.done += 1;
                    if !ok {
                        *failed.lock().unwrap_or_else(|e| e.into_inner()) += 1;
                        p.failed += 1;
                    }
                    p.message = format!("Files remaining: {}", p.total.saturating_sub(p.done));
                }
            });
        }
    });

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
    let client = reqwest::blocking::Client::new();
    let res = client.get(url).send().ok()?;
    if !res.status().is_success() {
        return None;
    }
    res.text().ok()
}

/// Download a URL to a local path. Returns true on success.
pub fn http_download_to(url: &str, path: &str) -> bool {
    let client = reqwest::blocking::Client::new();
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