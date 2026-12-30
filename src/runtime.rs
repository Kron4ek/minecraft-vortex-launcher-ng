// Java runtime downloading.
//
// Mojang publishes a list of all available Java runtimes at a fixed URL
// (`all.json`). Game version JSONs reference one of these runtimes through
// their `javaVersion.component` field (e.g. `"java-runtime-epsilon"`); when
// a version is downloaded, the runtime it needs is downloaded alongside it.
//
// Runtime files are served LZMA-compressed: the manifest entry carries both
// an `lzma` payload (small, compressed) and a `raw` payload (the real file).
// We download the `lzma` payload, verify its SHA1, decompress it, and verify
// the decompressed bytes against the `raw` SHA1/size. `link` entries duplicate
// another runtime file and are handled as local copies by the downloader.

use serde_json::Value;
use std::fs;
use std::path::Path;

use crate::download;
use crate::mc::DownloadEntry;
use crate::utils;

/// Fixed URL of the JSON listing all available Java runtimes per platform.
pub const JAVA_RUNTIME_INDEX_URL: &str =
    "https://piston-meta.mojang.com/v1/products/java-runtime/2ec0cc96c44e5a76b9c8b7c39df7210883d12871/all.json";

/// The runtime used when a version's JSON does not name one.
///
/// Very old versions (and mod-loader JSONs whose `inheritsFrom` ancestors
/// also omit it) have no `javaVersion.component`; Mojang's own launcher
/// runs them on the legacy Java 8 runtime.
pub const LEGACY_RUNTIME_COMPONENT: &str = "jre-legacy";

/// Resolve the Java runtime component a version needs from its version JSON.
///
/// The JSON must already be the fully `inheritsFrom`-merged one (see
/// `mc::load_effective_version_json`), so a mod-loader version whose parent
/// names a runtime inherits it; only when no JSON in the inheritance chain
/// specifies `javaVersion.component` does this fall back to `jre-legacy`.
pub fn runtime_component_for(json: &Value) -> String {
    json.get("javaVersion")
        .and_then(|jv| jv.get("component"))
        .and_then(|c| c.as_str())
        .filter(|c| !c.is_empty())
        .unwrap_or(LEGACY_RUNTIME_COMPONENT)
        .to_string()
}

/// The `all.json` platform key for the machine we are running on.
///
/// Mojang keys runtimes by OS AND architecture: `linux`, `linux-i386`,
/// `windows-x64`, `windows-x86`, `windows-arm64`, `mac-os`, `mac-os-arm64`.
/// Returns `None` on platforms Mojang does not publish runtimes for.
pub fn current_runtime_os_key() -> Option<&'static str> {
    let arch = std::env::consts::ARCH;
    Some(match std::env::consts::OS {
        "linux" => {
            if arch == "x86" {
                "linux-i386"
            } else {
                "linux"
            }
        }
        "windows" => match arch {
            "x86" => "windows-x86",
            "aarch64" => "windows-arm64",
            _ => "windows-x64",
        },
        "macos" => {
            if arch == "aarch64" {
                "mac-os-arm64"
            } else {
                "mac-os"
            }
        }
        _ => return None,
    })
}

/// Directory (relative to the launcher directory) a runtime is unpacked into.
pub fn runtime_dir(component: &str) -> String {
    format!("runtime/{}", component)
}

/// Lexically resolve `.` and `..` components in a manifest-relative path.
///
/// Runtime manifest `link` targets are relative to the link's own directory
/// (e.g. `../java.base/ADDITIONAL_LICENSE_INFO`), so they must be resolved
/// before being turned into a local path.
fn normalize_rel(path: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for comp in path.split('/') {
        match comp {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out.join("/")
}

fn parent_dir(path: &str) -> &str {
    match path.rsplit_once('/') {
        Some((parent, _)) => parent,
        None => "",
    }
}

/// Build the download entries for one runtime from its parsed manifest JSON.
///
/// Pure function (no network): given the manifest contents, produce the list
/// of entries the downloader needs. Files use the LZMA payload with the raw
/// SHA1/size as the expected result; `link` entries become local copies;
/// `directory` entries are returned as-is with empty URLs so the caller can
/// create them.
pub fn runtime_entries_from_manifest(manifest: &Value, component: &str) -> Vec<DownloadEntry> {
    let mut entries: Vec<DownloadEntry> = Vec::new();
    let base = runtime_dir(component);

    let files = match manifest.get("files").and_then(|f| f.as_object()) {
        Some(f) => f,
        None => return entries,
    };

    for (name, info) in files {
        let rel = format!("{}/{}", base, name);
        let executable = info.get("executable").and_then(|e| e.as_bool()).unwrap_or(false);

        match info.get("type").and_then(|t| t.as_str()).unwrap_or("") {
            "directory" => entries.push(DownloadEntry {
                path: rel,
                executable,
                ..Default::default()
            }),
            "file" => {
                let dl = match info.get("downloads").and_then(|d| d.as_object()) {
                    Some(d) => d,
                    None => continue,
                };
                let raw = dl.get("raw");
                let (url, size, hash, lzma_hash) =
                    if let Some(lzma) = dl.get("lzma").and_then(|l| l.as_object()) {
                        // Prefer the smaller LZMA payload; the final file on
                        // disk is the raw one, so size/hash come from it.
                        (
                            lzma.get("url").and_then(|u| u.as_str()).unwrap_or(""),
                            raw.and_then(|r| r.get("size")).and_then(|s| s.as_i64())
                                .unwrap_or(0),
                            raw.and_then(|r| r.get("sha1")).and_then(|s| s.as_str())
                                .unwrap_or(""),
                            lzma.get("sha1").and_then(|s| s.as_str()).unwrap_or(""),
                        )
                    } else if let Some(raw) = dl.get("raw").and_then(|r| r.as_object()) {
                        (
                            raw.get("url").and_then(|u| u.as_str()).unwrap_or(""),
                            raw.get("size").and_then(|s| s.as_i64()).unwrap_or(0),
                            raw.get("sha1").and_then(|s| s.as_str()).unwrap_or(""),
                            "",
                        )
                    } else {
                        continue;
                    };
                if url.is_empty() {
                    continue;
                }
                entries.push(DownloadEntry {
                    url: url.to_string(),
                    path: rel,
                    size,
                    hash: hash.to_string(),
                    lzma_hash: lzma_hash.to_string(),
                    executable,
                    ..Default::default()
                });
            }
            "link" => {
                let target = info.get("target").and_then(|t| t.as_str()).unwrap_or("");
                if target.is_empty() {
                    continue;
                }
                // Resolve the target relative to the link's own directory.
                let resolved = normalize_rel(&format!("{}/{}", parent_dir(name), target));
                entries.push(DownloadEntry {
                    path: rel,
                    copy_from: format!("{}/{}", base, resolved),
                    executable,
                    ..Default::default()
                });
            }
            _ => {}
        }
    }

    entries
}

/// Fetch the `all.json` runtime index, locate the given component for the
/// current platform, and download + SHA1-verify its runtime manifest.
///
/// The manifest SHA1 recorded in `all.json` is checked (with one retry, the
/// same policy used for the asset index), so a corrupted or tampered runtime
/// manifest is never accepted.
fn fetch_runtime_manifest(component: &str) -> Result<Value, String> {
    let text = download::http_get(JAVA_RUNTIME_INDEX_URL).ok_or_else(|| {
        "Failed to fetch the Java runtime index.".to_string()
    })?;
    let index: Value = serde_json::from_str(&text)
        .map_err(|_| "Failed to parse the Java runtime index.".to_string())?;

    let os_key = current_runtime_os_key()
        .ok_or_else(|| "No Java runtimes are available for this platform.".to_string())?;
    let url = index
        .get(os_key)
        .and_then(|o| o.get(component))
        .and_then(|l| l.as_array())
        .and_then(|l| l.first())
        .and_then(|e| e.get("manifest"))
        .and_then(|m| m.get("url"))
        .and_then(|u| u.as_str())
        .unwrap_or("")
        .to_string();
    let sha1 = index
        .get(os_key)
        .and_then(|o| o.get(component))
        .and_then(|l| l.as_array())
        .and_then(|l| l.first())
        .and_then(|e| e.get("manifest"))
        .and_then(|m| m.get("sha1"))
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .to_string();

    if url.is_empty() {
        return Err(format!(
            "No Java runtime '{}' is available for this platform.",
            component
        ));
    }

    // Download, then verify against the SHA1 recorded in the index. Retry
    // once if the hash does not match (mirrors the asset-index policy).
    for _ in 0..2 {
        let manifest_text = match download::http_get(&url) {
            Some(t) => t,
            None => continue,
        };
        if sha1.is_empty() || utils::sha1_hex_bytes(manifest_text.as_bytes()) == sha1 {
            return serde_json::from_str(&manifest_text)
                .map_err(|_| "Failed to parse the Java runtime manifest.".to_string());
        }
    }
    Err(format!(
        "Java runtime manifest for '{}' failed its SHA1 check.",
        component
    ))
}

/// Build the full list of download entries for the Java runtime required by a
/// game version (`javaVersion.component`). The returned entries include the
/// LZMA-wrapped runtime files, the link copies, and the directories.
pub fn build_runtime_download_entries(component: &str) -> Result<Vec<DownloadEntry>, String> {
    let manifest = fetch_runtime_manifest(component)?;
    let mut entries = runtime_entries_from_manifest(&manifest, component);

    // Create the directory entries up front (they carry no URL).
    for entry in entries.iter_mut() {
        if entry.url.is_empty() && entry.copy_from.is_empty() {
            let _ = fs::create_dir_all(Path::new(&entry.path));
        }
    }

    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Load a local runtime manifest JSON for testing; returns None when the
    /// sample file is not present (e.g. on a different machine).
    fn local_manifest() -> Option<Value> {
        let home = std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .ok()?;
        let text = fs::read_to_string(format!("{}/manifest.json", home)).ok()?;
        serde_json::from_str(&text).ok()
    }

    #[test]
    fn test_runtime_component_for() {
        use serde_json::json;
        // A JSON naming a runtime uses it as-is.
        assert_eq!(
            runtime_component_for(&json!({"javaVersion": {"component": "java-runtime-epsilon"}})),
            "java-runtime-epsilon"
        );
        // Missing, empty, or malformed javaVersion -> jre-legacy fallback.
        assert_eq!(runtime_component_for(&json!({})), "jre-legacy");
        assert_eq!(
            runtime_component_for(&json!({"javaVersion": {"component": ""}})),
            "jre-legacy"
        );
        assert_eq!(
            runtime_component_for(&json!({"javaVersion": {"component": 42}})),
            "jre-legacy"
        );
    }

    #[test]
    fn test_normalize_rel() {
        assert_eq!(normalize_rel("legal/../java.base/LICENSE"), "java.base/LICENSE");
        assert_eq!(normalize_rel("a/b/../c"), "a/c");
        assert_eq!(normalize_rel("a/./b"), "a/b");
        assert_eq!(normalize_rel("../x"), "x");
        assert_eq!(normalize_rel(""), "");
    }

    #[test]
    fn test_current_runtime_os_key() {
        let key = current_runtime_os_key();
        // On this machine a key must be produced for the known platforms.
        match std::env::consts::OS {
            "linux" | "windows" | "macos" => assert!(key.is_some()),
            _ => assert!(key.is_none()),
        }
    }

    #[test]
    fn test_runtime_entries_from_manifest() {
        let manifest = match local_manifest() {
            Some(m) => m,
            None => return, // sample manifest not available on this machine
        };

        let entries = runtime_entries_from_manifest(&manifest, "java-runtime-epsilon");
        assert!(!entries.is_empty());

        // bin/java must be present as an LZMA-wrapped executable.
        let java = entries
            .iter()
            .find(|e| e.path == "runtime/java-runtime-epsilon/bin/java")
            .expect("bin/java entry missing");
        assert!(!java.url.is_empty());
        assert!(!java.lzma_hash.is_empty(), "bin/java should use the lzma payload");
        assert_eq!(java.lzma_hash, "ef1119577cc202e8cb21b3f74846f21a0d36614b");
        assert_eq!(java.hash, "686bcb8435ffd8fef96ffcb84c4e1031ef6ac1bf");
        assert_eq!(java.size, 12328);
        assert!(java.executable);

        // A raw-only file must NOT claim an lzma hash.
        let modules = entries
            .iter()
            .find(|e| e.path == "runtime/java-runtime-epsilon/lib/modules")
            .expect("lib/modules entry missing");
        assert!(modules.lzma_hash.is_empty());
        assert!(!modules.url.is_empty());

        // Every link entry must resolve to a copy of a file entry that also
        // exists in the list (targets are relative to the link's directory).
        for link in entries.iter().filter(|e| !e.copy_from.is_empty()) {
            assert!(link.url.is_empty());
            assert!(entries.iter().any(|f| f.copy_from.is_empty() && f.path == link.copy_from));
        }

        // Directory entries carry no URL and no copy source.
        for dir in entries.iter().filter(|e| e.url.is_empty() && e.copy_from.is_empty()) {
            assert!(dir.size == 0 && dir.hash.is_empty());
        }
    }

    #[test]
    fn test_lzma_decompress_of_sample_jar() {
        // ~/jar is the LZMA payload of the manifest's bin/jar entry.
        let home = match std::env::var("HOME") {
            Ok(h) => h,
            Err(_) => return,
        };
        let compressed = match fs::read(format!("{}/jar", home)) {
            Ok(b) => b,
            Err(_) => return,
        };
        // The compressed payload's SHA1 must match the manifest's lzma entry.
        assert_eq!(
            utils::sha1_hex_bytes(&compressed),
            "2f365bf98101713f668cd290a6f5109b07afbb14"
        );

        let mut out = Vec::new();
        lzma_rs::lzma_decompress(&mut compressed.as_slice(), &mut out)
            .expect("lzma decompression failed");
        assert_eq!(out.len(), 12384);
        assert_eq!(
            utils::sha1_hex_bytes(&out),
            "c1b53d3ff25d0b7756fd8af1e106d4168f2161ef"
        );
    }
}