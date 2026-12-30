// Core Minecraft version parsing and launch logic.
//
// Handles BOTH the legacy format (`minecraftArguments` string + `natives`
// member on libraries) and the modern format (`arguments.game`/`arguments.jvm`
// arrays whose elements may be plain strings OR objects with `value`/`rules`,
// plus `default-user-jvm`, classifier-based natives, and `downloads.client`).
//
// Bugs fixed relative to the PureBasic original:
//  * Library classifier (e.g. `natives-linux`) was computed but never appended
//    to the library path  ->  fixed.
//  * Library rule evaluation zeroed `allowLib` on a non-linux "allow" rule even
//    when a linux "allow" rule also existed  ->  replaced with last-match-wins.
//  * Modern `arguments` object elements (`{"value": ..., "rules": ...}`) were
//    ignored because only plain-string elements were read  ->  now handled.
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::utils;

/// A single file to download: remote URL -> local path, with expected size and
/// (when known) the expected SHA1 hex digest used to verify integrity.
#[derive(Clone, Debug, Default)]
pub struct DownloadEntry {
    pub url: String,
    pub path: String,
    pub size: i64,
    /// Expected SHA1 hex digest; empty when the source provides none.
    pub hash: String,
    /// When non-empty, the payload served at `url` is an LZMA stream whose
    /// SHA1 is this value; it is decompressed before being written to
    /// `path` (Java runtime files are served lzma-compressed). The digest of
    /// the decompressed file is `hash`.
    pub lzma_hash: String,
    /// When non-empty, this entry is a local copy from this path instead of
    /// a network download (Java runtime manifest `link` entries). The copy
    /// is made after all network downloads have completed.
    pub copy_from: String,
    /// Mark the file executable after writing it (no-op on Windows).
    pub executable: bool,
}

// ---------------------------------------------------------------------------
// Rule evaluation (current platform)
// ---------------------------------------------------------------------------

/// Evaluate a Minecraft `rules` array for the platform we are running on
/// (`linux`, `windows` or `osx` — see `crate::utils::current_os_name`).
///
/// Semantics: an empty/absent rule list means "always allowed". Otherwise the
/// LAST rule that matches the current OS decides the outcome (last-match-wins),
/// which is the correct behaviour the PureBasic original got wrong.
pub fn rules_allow(rules: Option<&Value>) -> bool {
    let rules = match rules {
        None => return true,
        Some(Value::Array(a)) if a.is_empty() => return true,
        Some(v) => v,
    };
    let arr = match rules.as_array() {
        Some(a) => a,
        None => return true,
    };

    let mut result = false;
    for rule in arr {
        if rule_matches_os(rule) {
            result = rule.get("action").and_then(|a| a.as_str()) == Some("allow");
        }
    }
    result
}

/// Does a single rule match the current platform (`windows` on Windows,
/// `linux` on Linux, `osx` on macOS)?
///
/// All three `os` constraints are evaluated: `name`, `arch` and `versionRange`.
/// Ignoring `versionRange` in particular made Mojang's mutually exclusive GC
/// rules match at the same time — e.g. `26.4` allows `-XX:+UseZGC` on Windows
/// builds >= 10.0.17134 and `-XX:+UseG1GC` on builds < 10.0.17134, and without
/// the version check both were selected, which makes the JVM fail to start with
/// "Multiple garbage collectors selected".
fn rule_matches_os(rule: &Value) -> bool {
    // OS constraint.
    if let Some(os) = rule.get("os") {
        if let Some(name) = os.get("name").and_then(|n| n.as_str()) {
            if name != utils::current_os_name() {
                return false;
            }
        }
        if let Some(arch) = os.get("arch").and_then(|a| a.as_str()) {
            if !utils::arch_matches(arch) {
                return false;
            }
        }
        if let Some(range) = os.get("versionRange") {
            if !utils::version_range_allows(range) {
                return false;
            }
        }
    }
    // Feature constraint: this offline launcher provides no optional features
    // (demo, custom resolution, quick play), so any feature-gated rule is a
    // non-match.
    rule.get("features").is_none()
}

// ---------------------------------------------------------------------------
// Argument flattening (modern format)
// ---------------------------------------------------------------------------

/// Flatten a modern `arguments` array into a list of concrete argument strings.
///
/// Elements may be:
///  * a plain string -> used directly
///  * an object `{ "value": <string|[string]>, "rules": [...] }` -> used only if
///    its rules allow running on Linux.
fn flatten_arguments(arr: Option<&Value>) -> Vec<String> {
    let arr = match arr.and_then(|v| v.as_array()) {
        Some(a) => a,
        None => return Vec::new(),
    };

    let mut out = Vec::new();
    for element in arr {
        match element {
            Value::String(s) => out.push(s.clone()),
            Value::Object(_) => {
                if !rules_allow(element.get("rules")) {
                    continue;
                }
                match element.get("value") {
                    Some(Value::String(s)) => out.push(s.clone()),
                    Some(Value::Array(list)) => {
                        for v in list {
                            if let Some(s) = v.as_str() {
                                out.push(s.to_string());
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Version JSON loading / inheritsFrom merge
// ---------------------------------------------------------------------------

fn version_json_path(working_dir: &Path, version: &str) -> PathBuf {
    working_dir.join("versions").join(version).join(format!("{}.json", version))
}

fn client_jar_path(working_dir: &Path, version: &str) -> PathBuf {
    working_dir.join("versions").join(version).join(format!("{}.jar", version))
}

/// Walk the `inheritsFrom` chain starting at `version` and return the ancestor
/// version ids (nearest parent first), following multi-level inheritance until
/// a root JSON without `inheritsFrom` is reached. A visited set guards against
/// circular loops.
pub fn inherits_from_chain(working_dir: &Path, version: &str) -> Vec<String> {
    let mut chain: Vec<String> = Vec::new();
    let mut visited = vec![version.to_string()];
    let mut current = version.to_string();
    while let Ok(json) = serde_json::from_str::<Value>(&utils::file_read(&version_json_path(
        working_dir, &current,
    ))) {
        match json.get("inheritsFrom").and_then(|v| v.as_str()) {
            Some(parent) if !parent.is_empty() && !visited.iter().any(|v| v == parent) => {
                visited.push(parent.to_string());
                chain.push(parent.to_string());
                current = parent.to_string();
            }
            _ => break,
        }
    }
    chain
}

/// Load a version's JSON, recursively resolving `inheritsFrom`: the whole
/// ancestry chain is loaded and merged from the root parent down to the
/// youngest child (the official launcher's behaviour, which lets mod loaders
/// like Fabric/Forge/OptiFine reuse the vanilla files without duplicating
/// the entire manifest).
///
/// Merge rules (per the official launcher):
///  * scalar/object fields (mainClass, assets, type, time, releaseTime,
///    assetIndex, downloads, javaVersion, logging): the child overwrites the
///    parent when present;
///  * `libraries`: child entries come FIRST on the classpath (so modded
///    classes override vanilla ones), deduplicated by Maven coordinate;
///  * `arguments.game` / `arguments.jvm`: child entries are appended to the
///    end of the parent's lists;
///  * `minecraftArguments` (legacy string): the child replaces the parent's.
pub fn load_effective_version_json(working_dir: &Path, version: &str) -> Option<Value> {
    let child = serde_json::from_str::<Value>(&utils::file_read(&version_json_path(
        working_dir,
        version,
    )))
    .ok()?;

    // Collect the chain [child, parent, grandparent, ..., root]. A version
    // without `inheritsFrom` is standalone: the chain has one element.
    let mut chain: Vec<Value> = vec![child];
    let mut visited = vec![version.to_string()];
    loop {
        let parent_id = match chain
            .last()
            .and_then(|j| j.get("inheritsFrom"))
            .and_then(|v| v.as_str())
        {
            Some(p) if !p.is_empty() && !visited.iter().any(|v| v == p) => p.to_string(),
            _ => break,
        };
        visited.push(parent_id.clone());
        // A missing/corrupt parent JSON should not discard the child: merge
        // what we have rather than failing the whole load.
        let parent = match serde_json::from_str::<Value>(&utils::file_read(&version_json_path(
            working_dir,
            &parent_id,
        ))) {
            Ok(p) => p,
            Err(_) => break,
        };
        chain.push(parent);
    }

    // Merge from the root down: start with the root and fold each ancestor
    // (and finally the child) on top of it.
    let mut merged = chain.last().cloned()?;
    for json in chain.iter().rev().skip(1) {
        merged = merge_version_json(&merged, json);
    }
    Some(merged)
}

/// Deep-merge `child` onto `parent` following the official launcher's rules
/// (see `load_effective_version_json`).
fn merge_version_json(parent: &Value, child: &Value) -> Value {
    let mut merged = parent.as_object().cloned().unwrap_or_default();

    let child_obj = match child.as_object() {
        Some(o) => o,
        None => return child.clone(),
    };

    for (key, child_val) in child_obj {
        match key.as_str() {
            // Libraries: child entries first (modded classes win on the
            // classpath), then parent entries, deduplicated by exact Maven
            // coordinate (MCL-12570 workaround).
            "libraries" => {
                let mut libs: Vec<Value> = Vec::new();
                let mut seen: Vec<String> = Vec::new();
                for arr in [child_val.as_array(), parent.get("libraries").and_then(|v| v.as_array())]
                    .into_iter()
                    .flatten()
                {
                    for lib in arr {
                        let coord = lib.get("name").and_then(|n| n.as_str()).unwrap_or("");
                        if coord.is_empty() {
                            libs.push(lib.clone());
                            continue;
                        }
                        if !seen.iter().any(|c| c == coord) {
                            seen.push(coord.to_string());
                            libs.push(lib.clone());
                        }
                    }
                }
                merged.insert(key.to_string(), Value::Array(libs));
            }

            // Modern arguments: append the child's game/jvm entries to the
            // parent's lists; keys present only in the child are taken as-is.
            "arguments" => {
                let mut args_obj = parent
                    .get("arguments")
                    .and_then(|a| a.as_object())
                    .cloned()
                    .unwrap_or_default();
                if let Some(child_args) = child_val.as_object() {
                    for (arg_key, arg_val) in child_args {
                        match args_obj.get(arg_key).and_then(|v| v.as_array()) {
                            Some(existing) => {
                                let mut existing = existing.clone();
                                if let Value::Array(add) = arg_val {
                                    existing.extend(add.iter().cloned());
                                }
                                args_obj.insert(arg_key.clone(), Value::Array(existing));
                            }
                            None => {
                                args_obj.insert(arg_key.clone(), arg_val.clone());
                            }
                        }
                    }
                }
                merged.insert(key.to_string(), Value::Object(args_obj));
            }

            // Everything else (scalars, objects, legacy minecraftArguments):
            // the child overwrites the parent.
            _ => {
                merged.insert(key.clone(), child_val.clone());
            }
        }
    }
    Value::Object(merged)
}

// ---------------------------------------------------------------------------
// Java runtime selection
// ---------------------------------------------------------------------------

/// Resolve the Java binary for launching `version` from the runtimes that
/// have already been downloaded.
///
/// The version JSON's `javaVersion.component` names the runtime this version
/// needs; when it has been downloaded it lives in `runtime/<component>/`.
/// Versions whose (merged) JSON names no runtime fall back to `jre-legacy`
/// (see `runtime::runtime_component_for`). On Windows `javaw.exe` is
/// preferred (so no console window is shown), falling back to `java.exe`;
/// elsewhere the binary is `bin/java`.
///
/// Returns `None` when the runtime has not been downloaded or its Java
/// binary is missing — the caller then falls back to the system Java.
pub fn runtime_java_binary(working_dir: &Path, version: &str) -> Option<String> {
    let json = load_effective_version_json(working_dir, version)?;
    let component = crate::runtime::runtime_component_for(&json);

    let bin_dir = working_dir.join("runtime").join(component).join("bin");

    if cfg!(windows) {
        // Prefer javaw.exe so no console window appears; java.exe is the
        // fallback for runtimes that lack it.
        for exe in ["javaw.exe", "java.exe"] {
            let candidate = bin_dir.join(exe);
            if candidate.is_file() {
                return Some(candidate.to_string_lossy().to_string());
            }
        }
        return None;
    }

    let candidate = bin_dir.join("java");
    if candidate.is_file() {
        return Some(candidate.to_string_lossy().to_string());
    }
    None
}

/// List installed version ids (directories under `versions/` that contain a
/// matching `<id>.json`).
pub fn find_installed_versions(working_dir: &Path) -> Vec<String> {
    let mut versions = Vec::new();
    let dir = working_dir.join("versions");
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                if name == "." || name == ".." {
                    continue;
                }
                let json = path.join(format!("{}.json", name));
                if json.exists() {
                    versions.push(name.to_string());
                }
            }
        }
    }
    versions.sort();
    versions
}

// ---------------------------------------------------------------------------
// Libraries: classpath + natives + download entries
// ---------------------------------------------------------------------------

/// Split a Maven coordinate `group:artifact:version[:classifier]`.
struct LibName {
    group: String,
    artifact: String,
    version: String,
    classifier: String,
}

fn parse_lib_name(name: &str) -> Option<LibName> {
    let parts: Vec<&str> = name.split(':').collect();
    if parts.len() < 3 {
        return None;
    }
    Some(LibName {
        group: parts[0].to_string(),
        artifact: parts[1].to_string(),
        version: parts[2].to_string(),
        classifier: parts.get(3).copied().unwrap_or("").to_string(),
    })
}

/// Build the local repository-relative path for a library, e.g.
/// `org/lwjgl/lwjgl/3.4.3/lwjgl-3.4.3.jar` (+ `-classifier` when present).
fn lib_repo_path(ln: &LibName) -> String {
    let group_path = ln.group.replace('.', "/");
    let base = format!(
        "{}/{}/{}/{}-{}",
        group_path, ln.artifact, ln.version, ln.artifact, ln.version
    );
    if ln.classifier.is_empty() {
        base
    } else {
        format!("{}-{}", base, ln.classifier)
    }
}

/// Process all libraries of an (already merged) version JSON.
///
/// Returns:
///  * `classpath` — colon-separated absolute jar paths for the JVM `-cp`.
///  * `downloads` — entries to fetch (only when `prepare_for_download`).
///  * extracts the platform's natives jar (`natives-windows` / `natives-linux`
///    / `natives-osx`) into `versions/<version>/natives`.
pub fn process_libraries(
    version_json: &Value,
    working_dir: &Path,
    version: &str,
    prepare_for_download: bool,
) -> (String, Vec<DownloadEntry>) {
    let mut classpath = String::new();
    let mut downloads: Vec<DownloadEntry> = Vec::new();

    let libs = match version_json.get("libraries").and_then(|v| v.as_array()) {
        Some(a) => a,
        None => return (classpath, downloads),
    };

    let natives_dir = working_dir
        .join("versions")
        .join(version)
        .join("natives");

    for lib in libs {
        if !rules_allow(lib.get("rules")) {
            continue;
        }

        let name = match lib.get("name").and_then(|n| n.as_str()) {
            Some(n) => n,
            None => continue,
        };
        let ln = match parse_lib_name(name) {
            Some(l) => l,
            None => continue,
        };

        // Repository path for this entry's own artifact (includes the
        // classifier when the name carries one, e.g. `:natives-linux`).
        let base_repo = lib_repo_path(&ln);
        let has_old_natives_member = lib.get("natives").is_some();
        let platform_natives = utils::natives_classifier();
        let is_natives_classifier = ln.classifier == platform_natives;

        // ---- Legacy natives-member library --------------------------------
        // The artifact is the base jar (goes on the classpath) while the
        // `classifiers` hold the per-OS native jars. Fetch both, extract the
        // natives for the current OS, and keep the base jar on the classpath.
        if has_old_natives_member && !is_natives_classifier {
            let base_abs = working_dir
                .join("libraries")
                .join(format!("{}.jar", base_repo));
            // Legacy `natives` is keyed by OS name; if this OS has no entry
            // there are no natives to fetch for it (do not guess a classifier
            // name that does not exist in `downloads.classifiers`).
            let os_natives = match lib
                .get("natives")
                .and_then(|n| n.get(utils::current_os_name()))
                .and_then(|c| c.as_str())
            {
                Some(c) => c.to_string(),
                None => {
                    if prepare_for_download {
                        if let Some(artifact) = lib.get("downloads").and_then(|d| d.get("artifact")) {
                            let (url, size, hash) = download_obj_info(artifact);
                            if !url.is_empty() {
                                downloads.push(DownloadEntry {
                                    url,
                                    path: format!("libraries/{}.jar", base_repo),
                                    size,
                                    hash,
                                    ..Default::default()
                                });
                            }
                        }
                    }
                    classpath.push_str(&format!(
                        "{}{}",
                        base_abs.display(),
                        utils::classpath_separator()
                    ));
                    continue;
                }
            };
            let nat_repo = format!("{}-{}", base_repo, os_natives);
            let nat_abs = working_dir
                .join("libraries")
                .join(format!("{}.jar", nat_repo));

            if prepare_for_download {
                if let Some(artifact) = lib.get("downloads").and_then(|d| d.get("artifact")) {
                    let (url, size, hash) = download_obj_info(artifact);
                    if !url.is_empty() {
                        downloads.push(DownloadEntry {
                            url,
                            path: format!("libraries/{}.jar", base_repo),
                            size,
                            hash,
                            ..Default::default()
                        });
                    }
                }
                let (nat_url, nat_size, nat_hash) =
                    classifier_download_url(lib, &nat_repo, &os_natives);
                if !nat_url.is_empty() {
                    downloads.push(DownloadEntry {
                        url: nat_url,
                        path: format!("libraries/{}.jar", nat_repo),
                        size: nat_size,
                        hash: nat_hash,
                        ..Default::default()
                    });
                }
            }

            extract_natives_jar(&nat_abs, &natives_dir);
            classpath.push_str(&format!(
                "{}{}",
                base_abs.display(),
                utils::classpath_separator()
            ));
            continue;
        }

        // ---- Modern classifier natives OR regular library -----------------
        let local_abs = working_dir
            .join("libraries")
            .join(format!("{}.jar", base_repo));

        if prepare_for_download {
            let (url, size, hash) = library_download_info(lib, &ln, &base_repo);
            if !url.is_empty() {
                downloads.push(DownloadEntry {
                    url,
                    path: format!("libraries/{}.jar", base_repo),
                    size,
                    hash,
                    ..Default::default()
                });
            }
        }

        if is_natives_classifier {
            // Extract the platform's natives jar and also keep it on the
            // classpath (LWJGL 3 can load natives from the classpath as a
            // fallback).
            extract_natives_jar(&local_abs, &natives_dir);
            classpath.push_str(&format!(
                "{}{}",
                local_abs.display(),
                utils::classpath_separator()
            ));
            continue;
        }

        // Regular library -> classpath.
        classpath.push_str(&format!(
            "{}{}",
            local_abs.display(),
            utils::classpath_separator()
        ));
    }

    (classpath, downloads)
}

/// Extract (url, size, sha1) from a `downloads` sub-object.
fn download_obj_info(obj: &Value) -> (String, i64, String) {
    let url = obj.get("url").and_then(|u| u.as_str()).unwrap_or("").to_string();
    let size = obj.get("size").and_then(|s| s.as_i64()).unwrap_or(0);
    let hash = obj.get("sha1").and_then(|s| s.as_str()).unwrap_or("").to_string();
    (url, size, hash)
}

/// Resolve the download URL + size + sha1 for a library entry.
fn library_download_info(lib: &Value, ln: &LibName, repo_path: &str) -> (String, i64, String) {
    if let Some(downloads) = lib.get("downloads") {
        // Prefer the explicit artifact.
        if let Some(artifact) = downloads.get("artifact") {
            let (url, size, hash) = download_obj_info(artifact);
            if !url.is_empty() {
                return (url, size, hash);
            }
        }
        // Natives classifier.
        if !ln.classifier.is_empty() {
            if let Some(classifiers) = downloads.get("classifiers") {
                if let Some(nat) = classifiers.get(utils::natives_classifier()) {
                    let (url, size, hash) = download_obj_info(nat);
                    if !url.is_empty() {
                        return (url, size, hash);
                    }
                }
            }
        }
    }

    // Fallback: legacy `url` prefix + coordinate, or the default Maven repo.
    let jar = format!("{}.jar", repo_path);
    if let Some(prefix) = lib.get("url").and_then(|u| u.as_str()) {
        return (format!("{}{}", prefix, jar), 0, String::new());
    }
    (format!("https://libraries.minecraft.net/{}", jar), 0, String::new())
}

/// Resolve the download URL + size + sha1 for a specific classifier jar. Used
/// for legacy `natives`-member libraries whose per-OS native jars live under
/// `downloads.classifiers`, keyed by the value of the `natives` member for
/// the current OS (e.g. `"windows"` / `"linux"` / `"osx"`), not by the
/// modern `natives-<os>` classifier name.
fn classifier_download_url(lib: &Value, nat_repo: &str, os_natives: &str) -> (String, i64, String) {
    if let Some(classifiers) = lib.get("downloads").and_then(|d| d.get("classifiers")) {
        for key in [os_natives, utils::natives_classifier().as_str()] {
            if let Some(nat) = classifiers.get(key) {
                let (url, size, hash) = download_obj_info(nat);
                if !url.is_empty() {
                    return (url, size, hash);
                }
            }
        }
    }
    let jar = format!("{}.jar", nat_repo);
    if let Some(prefix) = lib.get("url").and_then(|u| u.as_str()) {
        return (format!("{}{}", prefix, jar), 0, String::new());
    }
    (format!("https://libraries.minecraft.net/{}", jar), 0, String::new())
}

/// Extract every file from a natives jar into `dest` (skipping directories).
fn extract_natives_jar(jar_path: &Path, dest: &Path) {
    let file = match fs::File::open(jar_path) {
        Ok(f) => f,
        Err(_) => return,
    };
    let mut archive = match zip::ZipArchive::new(file) {
        Ok(a) => a,
        Err(_) => return,
    };
    let _ = fs::create_dir_all(dest);
    for i in 0..archive.len() {
        let mut entry = match archive.by_index(i) {
            Ok(e) => e,
            Err(_) => continue,
        };
        if !entry.is_file() {
            continue;
        }
        let name = match entry.enclosed_name() {
            Some(n) => n,
            None => continue,
        };
        let out_path = dest.join(name);
        if let Some(parent) = out_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        // Skip if already present (mirrors the original's "only if missing").
        if out_path.exists() {
            continue;
        }
        let mut buf = Vec::new();
        if std::io::Read::read_to_end(&mut entry, &mut buf).is_ok() {
            let _ = fs::write(&out_path, buf);
        }
    }
}

// ---------------------------------------------------------------------------
// Assets -> resources (legacy / pre-1.6 index remapping)
// ---------------------------------------------------------------------------

/// For `pre-1.6` / `legacy` asset indexes, copy each object into
/// `resources/<virtual path>` using the hash from the index.
pub fn assets_to_resources(working_dir: &Path, assets_index: &str) {
    let index_path = working_dir.join("assets").join("indexes").join(format!("{}.json", assets_index));
    let index: Value = match serde_json::from_str(&utils::file_read(&index_path)) {
        Ok(v) => v,
        Err(_) => return,
    };

    let objects = match index.get("objects").and_then(|o| o.as_object()) {
        Some(o) => o,
        None => return,
    };

    for (file_name, obj) in objects {
        let hash = obj.get("hash").and_then(|h| h.as_str()).unwrap_or("");
        let size = obj.get("size").and_then(|s| s.as_i64()).unwrap_or(-1);
        if hash.is_empty() {
            continue;
        }
        let resources_path = working_dir.join("resources").join(file_name);
        if utils::file_size(&resources_path) == size {
            continue;
        }
        let src = working_dir
            .join("assets")
            .join("objects")
            .join(&hash[0..2.min(hash.len())])
            .join(hash);
        let _ = fs::create_dir_all(resources_path.parent().unwrap_or(Path::new(".")));
        if let Ok(bytes) = fs::read(&src) {
            let _ = fs::write(&resources_path, bytes);
        }
    }
}

// ---------------------------------------------------------------------------
// Launch string assembly
// ---------------------------------------------------------------------------

pub struct LaunchParams {
    pub player_name: String,
    pub client_version: String,
    pub ram_amount: String,
    pub java_binary: String,
    pub custom_launch_args: String,
    /// When true the user explicitly enabled "Use custom launch parameters"
    /// and `custom_launch_args` must be used verbatim.
    pub use_custom_params: bool,
    pub working_dir: PathBuf,
    /// Microsoft account session (present when logged in). When `None` the
    /// game is launched in offline mode.
    pub access_token: Option<String>,
    /// The Minecraft profile UUID of the logged-in account.
    pub profile_uuid: Option<String>,
    /// The Xbox XUID of the logged-in account (may be empty).
    pub xuid: Option<String>,
}

/// Build the full argument vector used to launch the game.
///
/// Returns `Ok(args)` where `args[0..]` are the JVM arguments (the java binary
/// itself is `LaunchParams::java_binary`). On failure an `Err(message)` suitable
/// for an error dialog is returned.
/// JVM flags that select a garbage collector. Only one of them may be passed
/// to the JVM, otherwise it aborts with "Multiple garbage collectors selected".
const GC_FLAGS: &[&str] = &[
    "-XX:+UseG1GC",
    "-XX:+UseParallelGC",
    "-XX:+UseSerialGC",
    "-XX:+UseZGC",
    "-XX:+UseShenandoahGC",
    "-XX:+UseEpsilonGC",
];

/// Keep only the LAST garbage-collector selection in `args`, dropping any
/// earlier ones. Version JSON rules are meant to select exactly one GC per OS,
/// but a rule that cannot be evaluated may let two through.
fn keep_last_gc_selector(args: &mut Vec<String>) {
    let last = match args.iter().rposition(|a| GC_FLAGS.contains(&a.as_str())) {
        Some(i) => i,
        None => return,
    };
    let mut idx = 0usize;
    args.retain(|a| {
        let is_gc = GC_FLAGS.contains(&a.as_str());
        let keep = !is_gc || idx == last;
        idx += 1;
        keep
    });
}

pub fn build_launch_args(
    params: &LaunchParams,
    download_missing_libs: bool,
) -> Result<Vec<String>, String> {
    let working_dir = &params.working_dir;
    let client_version = &params.client_version;

    // --- java availability check -------------------------------------------
    let java_check = std::process::Command::new(&params.java_binary)
        .arg("-version")
        .current_dir(working_dir)
        .output();
    match java_check {
        Ok(out) if out.status.success() => {}
        _ => {
            return Err(
                "Java not found! Check if Java installed.\n\nOr check if path to Java binary is correct."
                    .to_string(),
            );
        }
    }

    // --- version json -------------------------------------------------------
    let version_json = load_effective_version_json(working_dir, client_version)
        .ok_or_else(|| "Client json file is missing!".to_string())?;

    let client_jar = client_jar_path(working_dir, client_version);
    if utils::file_size(&client_jar) <= 0 {
        // Mod-loader versions (Fabric/Forge/OptiFine) typically have no client
        // jar of their own: fall back to the client JAR of the nearest
        // installed ancestor in the recursive `inheritsFrom` chain (the
        // official launcher uses the root parent's jar).
        for ancestor in inherits_from_chain(working_dir, client_version) {
            let ancestor_jar = client_jar_path(working_dir, &ancestor);
            if utils::file_size(&ancestor_jar) > 0 {
                let _ = fs::create_dir_all(client_jar.parent().unwrap());
                let _ = fs::copy(&ancestor_jar, &client_jar);
                break;
            }
        }
        if utils::file_size(&client_jar) <= 0 {
            return Err("Client jar file is missing!".to_string());
        }
    }

    // --- libraries / classpath ---------------------------------------------
    let (libraries_string, lib_downloads) = process_libraries(
        &version_json,
        working_dir,
        client_version,
        download_missing_libs,
    );

    if download_missing_libs && !lib_downloads.is_empty() {
        crate::download::download_entries_sync(&lib_downloads);
    }

    // --- assets index -------------------------------------------------------
    let assets_index = version_json
        .get("assets")
        .and_then(|a| a.as_str())
        .unwrap_or("")
        .to_string();

    // releaseTime heuristic for pre-1.6 asset fallback (kept from original).
    let release_time = version_json
        .get("releaseTime")
        .and_then(|t| t.as_str())
        .and_then(parse_release_time_score)
        .unwrap_or(0);

    let mut assets_index = assets_index;
    if assets_index.is_empty() {
        // Modern JSONs carry the index id in `assetIndex.id` even when the
        // legacy `assets` field is absent; only fall back to the release-time
        // heuristic for ancient versions that have neither.
        assets_index = version_json
            .get("assetIndex")
            .and_then(|a| a.get("id"))
            .and_then(|i| i.as_str())
            .unwrap_or("")
            .to_string();
    }
    if assets_index.is_empty() {
        assets_index = if release_time > 0 && release_time < 734925 {
            "pre-1.6".to_string()
        } else {
            "legacy".to_string()
        };
    }

    if assets_index == "pre-1.6" || assets_index == "legacy" {
        assets_to_resources(working_dir, &assets_index);
    }

    // --- logging config -----------------------------------------------------
    let log_conf_argument = version_json
        .get("logging")
        .and_then(|l| l.get("client"))
        .and_then(|c| c.get("file"))
        .and_then(|f| f.get("id"))
        .and_then(|id| id.as_str())
        .map(|id| {
            format!(
                "-Dlog4j.configurationFile={}",
                working_dir.join("assets").join("log_configs").join(id).display()
            )
        })
        .unwrap_or_default();

    // --- main class ---------------------------------------------------------
    let main_class = version_json
        .get("mainClass")
        .and_then(|m| m.as_str())
        .unwrap_or("")
        .to_string();

    // --- session / uuid -----------------------------------------------------
    // When a Microsoft account session is present, use the real profile UUID
    // and access token; otherwise fall back to the offline-mode UUID.
    let online = params
        .access_token
        .as_ref()
        .filter(|t| !t.is_empty())
        .is_some();
    let uuid = match params.profile_uuid.as_ref() {
        Some(u) if !u.is_empty() => u.clone(),
        _ => utils::offline_uuid(&params.player_name),
    };
    let access_token = params
        .access_token
        .clone()
        .unwrap_or_else(|| "00000000000000000000000000000000".to_string());
    let auth_xuid = params
        .xuid
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "0000".to_string());
    let user_type = if online { "msa" } else { "mojang" };

    // --- assemble JVM + game arguments -------------------------------------
    let mut jvm_args: Vec<String> = Vec::new();
    let mut game_args: Vec<String> = Vec::new();

    let arguments = version_json.get("arguments");
    let minecraft_arguments = version_json.get("minecraftArguments");

    // An `arguments` object with neither a `jvm` nor a `game` list (e.g. an
    // empty object) carries no usable modern arguments: fall through to the
    // legacy `minecraftArguments` handling, which also supplies `-cp`.
    let is_modern = arguments
        .and_then(|a| a.get("jvm").or_else(|| a.get("game")))
        .is_some();
    if is_modern {
        let args_obj = arguments.unwrap();
        // Modern format.
        if !params.use_custom_params {
            // Inject the JSON's default-user-jvm tuning only when the user has
            // NOT supplied their own launch parameters. Otherwise the user's
            // custom args are the single source of JVM tuning, which avoids
            // selecting two garbage collectors at once.
            let mut default_user_jvm = flatten_arguments(args_obj.get("default-user-jvm"));
            // The launcher manages heap size via the RAM setting; drop any
            // -Xmx/-Xms from default-user-jvm so the user's choice wins.
            default_user_jvm.retain(|a| !a.starts_with("-Xmx") && !a.starts_with("-Xms"));
            jvm_args.extend(default_user_jvm);
        }
        jvm_args.extend(flatten_arguments(args_obj.get("jvm")));
        game_args.extend(flatten_arguments(args_obj.get("game")));

        // Safety net on top of `rules` evaluation: keep only ONE garbage
        // collector selection coming from the version JSON. A rule whose OS
        // version cannot be determined (or a version JSON that selects two GCs
        // unconditionally) would otherwise make the JVM refuse to start with
        // "Multiple garbage collectors selected".
        keep_last_gc_selector(&mut jvm_args);
    } else {
        // Legacy format (or a version carrying neither field): parse the
        // space-separated `minecraftArguments` string when present.
        if let Some(ma) = minecraft_arguments.and_then(|m| m.as_str()) {
            for tok in ma.split_whitespace() {
                game_args.push(tok.to_string());
            }
        }
        // Manual JVM args (original behaviour when no modern jvm array exists).
        let natives_path = working_dir
            .join("versions")
            .join(client_version)
            .join("natives");
        jvm_args.push(format!("-Djava.library.path={}", natives_path.display()));
        jvm_args.push("-cp".to_string());
        jvm_args.push(format!("{}{}", libraries_string, client_jar.display()));
    }

    // The classpath placeholder used by the modern `jvm` array.
    let classpath = format!("{}{}", libraries_string, client_jar.display());

    // --- JVM tuning arguments ----------------------------------------------
    //
    // Policy: arguments supplied by the version JSON are preferred when the
    // JSON provides them, UNLESS the user enabled "Use custom launch
    // parameters". This prevents duplicate / conflicting GC selection: the
    // modern `default-user-jvm` may select e.g. ZGC while a launcher-side
    // default selects G1GC, producing "Multiple garbage collectors selected".
    let has_modern_arguments = version_json.get("arguments").is_some();

    let mut custom_args: Vec<String> = Vec::new();
    custom_args.push(format!("-Xmx{}M", params.ram_amount));

    if params.use_custom_params {
        // User explicitly provided custom launch parameters: use them verbatim.
        for tok in params.custom_launch_args.split_whitespace() {
            custom_args.push(tok.to_string());
        }
    } else if !has_modern_arguments {
        // Legacy format carries no JVM tuning in the JSON, so fall back to the
        // launcher's built-in defaults (old vs new chosen by release time).
        let defaults = if release_time > 0 && release_time < 736780 {
            "-XX:+UseConcMarkSweepGC -XX:+CMSIncrementalMode -XX:-UseAdaptiveSizePolicy -Xmn128M"
        } else {
            "-Xss1M -XX:+UnlockExperimentalVMOptions -XX:+UseG1GC -XX:G1NewSizePercent=20 -XX:G1ReservePercent=20 -XX:MaxGCPauseMillis=50 -XX:G1HeapRegionSize=32M"
        };
        for tok in defaults.split_whitespace() {
            custom_args.push(tok.to_string());
        }
    }
    // else: modern format without custom params -> the JSON's
    // `default-user-jvm` / `jvm` arrays already provide JVM tuning; nothing
    // extra is added here so no GC is selected twice.

    // An explicit user choice of GC beats whatever the version JSON selected.
    let user_picked_gc = custom_args.iter().any(|a| GC_FLAGS.contains(&a.as_str()));
    if user_picked_gc {
        jvm_args.retain(|a| !GC_FLAGS.contains(&a.as_str()));
    }

    // --- build final argument list -----------------------------------------
    let mut args: Vec<String> = Vec::new();
    args.extend(custom_args);
    args.push("-Dlog4j2.formatMsgNoLookups=true".to_string());
    if !log_conf_argument.is_empty() {
        args.push(log_conf_argument);
    }
    args.extend(jvm_args);
    args.push(main_class);
    args.extend(game_args);

    // --- placeholder substitution ------------------------------------------
    let natives_path = working_dir
        .join("versions")
        .join(client_version)
        .join("natives");

    for arg in args.iter_mut() {
        *arg = arg
            .replace("${auth_player_name}", &params.player_name)
            .replace("${version_name}", client_version)
            .replace("${game_directory}", &params.working_dir.display().to_string())
            .replace(
                "${assets_root}",
                &working_dir.join("assets").display().to_string(),
            )
            .replace("${auth_uuid}", &uuid)
            .replace("${auth_access_token}", &access_token)
            .replace("${clientid}", "0000")
            .replace("${auth_xuid}", &auth_xuid)
            .replace("${user_properties}", "{}")
            .replace("${user_type}", user_type)
            .replace("${version_type}", "release")
            .replace("${assets_index_name}", &assets_index)
            .replace("${auth_session}", &access_token)
            .replace(
                "${game_assets}",
                &working_dir.join("resources").display().to_string(),
            )
            .replace("${classpath}", &classpath)
            .replace(
                "${library_directory}",
                &working_dir.join("libraries").display().to_string(),
            )
            .replace("${classpath_separator}", utils::classpath_separator())
            .replace("${natives_directory}", &natives_path.display().to_string())
            .replace("${launcher_name}", "vortex")
            .replace("${launcher_version}", crate::LAUNCHER_VERSION)
            .replace("${resolution_width}", "")
            .replace("${resolution_height}", "")
            .replace("${quickPlayPath}", "")
            .replace("${quickPlaySingleplayer}", "")
            .replace("${quickPlayMultiplayer}", "")
            .replace("${quickPlayRealms}", "");
    }

    Ok(args)
}

/// Approximate the original's release-time score used to detect pre-1.6:
/// `year * 365 + month * 30`.
fn parse_release_time_score(s: &str) -> Option<i64> {
    // Format like "2026-09-15T11:23:02+00:00" -> fields separated by '-' and 'T'.
    let date = s.split('T').next().unwrap_or("");
    let mut it = date.split('-');
    let year: i64 = it.next()?.parse().ok()?;
    let month: i64 = it.next()?.parse().ok()?;
    Some(year * 365 + month * 30)
}

/// Persist launcher_profiles.json (kept from the original for compatibility).
pub fn generate_profile_json(working_dir: &Path, config: &mut Config) -> bool {
    let file = working_dir.join("launcher_profiles.json");
    let last_size = config.get_int("LastProfilesJsonSize", 89);
    let mut size = utils::file_size(&file);

    let mut recreated = false;
    if size <= 0 {
        let _ = fs::remove_file(&file);
        let contents = "{ \"profiles\": { \"justProfile\": { \"name\": \"justProfile\", \"lastVersionId\": \"1.12.2\" } } }\r\n";
        if fs::write(&file, contents).is_ok() {
            size = utils::file_size(&file);
            recreated = true;
        }
    }

    // A (re)created file counts as changed even if the default content size
    // happens to equal the previously recorded size.
    let force = recreated || size != last_size as i64;
    config.set_int("LastProfilesJsonSize", size as i32);
    force
}

/// Rename a version directory/file set that contains spaces (mirrors
/// `removeSpacesFromVersionName`).
pub fn remove_spaces_from_version_name(working_dir: &Path, version: &str) -> String {
    let new_name = version.replace(' ', "-");
    if new_name == version {
        return new_name;
    }
    let base = working_dir.join("versions");
    let old_dir = base.join(version);
    // The JSON is authoritative: discovery and loading key off `<id>.json`,
    // so rename it first. Best-effort rename the jar too (it may not exist
    // for mod-loader versions), then rename the directory only if the JSON
    // rename succeeded, otherwise leave the old directory untouched.
    let _ = fs::rename(
        old_dir.join(format!("{}.jar", version)),
        old_dir.join(format!("{}.jar", new_name)),
    );
    let json_ok = fs::rename(
        old_dir.join(format!("{}.json", version)),
        old_dir.join(format!("{}.json", new_name)),
    )
    .is_ok();
    if json_ok {
        let _ = fs::rename(old_dir, base.join(&new_name));
        new_name
    } else {
        version.to_string()
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    fn write_version(dir: &Path, id: &str, value: &Value) {
        let vdir = dir.join("versions").join(id);
        fs::create_dir_all(&vdir).unwrap();
        fs::write(vdir.join(format!("{}.json", id)), value.to_string()).unwrap();
    }

    #[test]
    fn test_runtime_java_binary_selection() {
        let dir = std::env::temp_dir().join("vlauncher_mc_test_runtime_java");
        let _ = fs::remove_dir_all(&dir);

        // A version whose JSON requires java-runtime-epsilon.
        write_version(
            &dir,
            "needver",
            &json!({
                "id": "needver",
                "javaVersion": {"component": "java-runtime-epsilon", "majorVersion": 25}
            }),
        );

        // Runtime not downloaded yet -> None (the system Java is used).
        assert!(runtime_java_binary(&dir, "needver").is_none());

        // A version without javaVersion falls back to jre-legacy: None while
        // that runtime has not been downloaded, its Java binary once it has.
        write_version(&dir, "plain", &json!({"id": "plain"}));
        assert!(runtime_java_binary(&dir, "plain").is_none());
        let legacy_bin = dir.join("runtime").join("jre-legacy").join("bin");
        fs::create_dir_all(&legacy_bin).unwrap();
        if cfg!(windows) {
            fs::write(legacy_bin.join("java.exe"), b"fake").unwrap();
            assert_eq!(
                runtime_java_binary(&dir, "plain").unwrap(),
                legacy_bin.join("java.exe").to_string_lossy().to_string()
            );
        } else {
            fs::write(legacy_bin.join("java"), b"fake").unwrap();
            assert_eq!(
                runtime_java_binary(&dir, "plain").unwrap(),
                legacy_bin.join("java").to_string_lossy().to_string()
            );
        }

        // A mod-loader-style version inherits the parent's runtime through
        // `inheritsFrom`; only when the whole chain names no runtime does
        // the jre-legacy fallback apply.
        write_version(
            &dir,
            "parent",
            &json!({
                "id": "parent",
                "javaVersion": {"component": "java-runtime-gamma"}
            }),
        );
        write_version(
            &dir,
            "child",
            &json!({"id": "child", "inheritsFrom": "parent"}),
        );
        let gamma_bin = dir.join("runtime").join("java-runtime-gamma").join("bin");
        fs::create_dir_all(&gamma_bin).unwrap();
        if cfg!(windows) {
            fs::write(gamma_bin.join("javaw.exe"), b"fake").unwrap();
        } else {
            fs::write(gamma_bin.join("java"), b"fake").unwrap();
        }
        assert_eq!(
            runtime_java_binary(&dir, "child").unwrap(),
            if cfg!(windows) {
                gamma_bin.join("javaw.exe")
            } else {
                gamma_bin.join("java")
            }
            .to_string_lossy()
            .to_string()
        );

        // Runtime downloaded -> its Java binary is returned.
        let bin = dir.join("runtime").join("java-runtime-epsilon").join("bin");
        fs::create_dir_all(&bin).unwrap();
        if cfg!(windows) {
            fs::write(bin.join("javaw.exe"), b"fake").unwrap();
            fs::write(bin.join("java.exe"), b"fake").unwrap();
            // javaw.exe is preferred over java.exe.
            assert_eq!(
                runtime_java_binary(&dir, "needver").unwrap(),
                bin.join("javaw.exe").to_string_lossy().to_string()
            );
            // Without javaw.exe, java.exe is used instead.
            fs::remove_file(bin.join("javaw.exe")).unwrap();
            assert_eq!(
                runtime_java_binary(&dir, "needver").unwrap(),
                bin.join("java.exe").to_string_lossy().to_string()
            );
            // With neither, fall back to the system Java.
            fs::remove_file(bin.join("java.exe")).unwrap();
            assert!(runtime_java_binary(&dir, "needver").is_none());
        } else {
            fs::write(bin.join("java"), b"fake").unwrap();
            assert_eq!(
                runtime_java_binary(&dir, "needver").unwrap(),
                bin.join("java").to_string_lossy().to_string()
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_recursive_inherits_from_merge() {
        let dir = std::env::temp_dir().join("vlauncher_mc_test_recursive");
        let _ = fs::remove_dir_all(&dir);

        // Root version.
        write_version(
            &dir,
            "grand",
            &json!({
                "id": "grand",
                "mainClass": "GrandMain",
                "assets": "grand-assets",
                "libraries": [{"name": "a:b:1.0"}],
                "arguments": {"jvm": ["-Xgrand"], "game": ["--grand"]}
            }),
        );
        // Middle version inheriting from the root.
        write_version(
            &dir,
            "parent",
            &json!({
                "id": "parent",
                "inheritsFrom": "grand",
                "mainClass": "ParentMain",
                "libraries": [{"name": "c:d:1.0"}, {"name": "a:b:1.0"}],
                "arguments": {"jvm": ["-Xparent"]}
            }),
        );
        // Child inheriting from the middle version.
        write_version(
            &dir,
            "child",
            &json!({
                "id": "child",
                "inheritsFrom": "parent",
                "mainClass": "ChildMain",
                "libraries": [{"name": "a:b:1.0"}, {"name": "e:f:1.0"}],
                "arguments": {"game": ["--child"]}
            }),
        );

        let merged = load_effective_version_json(&dir, "child").expect("merged json");

        // Scalar fields: child wins.
        assert_eq!(merged.get("mainClass").and_then(|v| v.as_str()), Some("ChildMain"));
        // Fields only defined by an ancestor are inherited.
        assert_eq!(merged.get("assets").and_then(|v| v.as_str()), Some("grand-assets"));

        // Libraries: child first, deduplicated by Maven coordinate.
        let libs = merged.get("libraries").and_then(|v| v.as_array()).expect("libraries");
        let names: Vec<&str> = libs.iter().map(|l| l.get("name").and_then(|n| n.as_str()).unwrap_or("")).collect();
        assert_eq!(names, vec!["a:b:1.0", "e:f:1.0", "c:d:1.0"]);

        // Arguments: child entries appended to the parent's lists.
        let args = merged.get("arguments").expect("arguments");
        let jvm = args.get("jvm").and_then(|v| v.as_array()).expect("jvm");
        let jvm_names: Vec<&str> = jvm.iter().map(|v| v.as_str().unwrap_or("")).collect();
        assert_eq!(jvm_names, vec!["-Xgrand", "-Xparent"]);
        let game = args.get("game").and_then(|v| v.as_array()).expect("game");
        let game_names: Vec<&str> = game.iter().map(|v| v.as_str().unwrap_or("")).collect();
        assert_eq!(game_names, vec!["--grand", "--child"]);

        let chain = inherits_from_chain(&dir, "child");
        assert_eq!(chain, vec!["parent".to_string(), "grand".to_string()]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_circular_inherits_from_terminates() {
        let dir = std::env::temp_dir().join("vlauncher_mc_test_cycle");
        let _ = fs::remove_dir_all(&dir);
        write_version(&dir, "a", &json!({"id": "a", "inheritsFrom": "b"}));
        write_version(&dir, "b", &json!({"id": "b", "inheritsFrom": "a"}));

        // Must not loop forever; the cycle guard breaks the chain.
        let merged = load_effective_version_json(&dir, "a").expect("merged");
        assert!(merged.get("id").is_some());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_keep_last_gc_selector() {
        let mut args = vec![
            "-XX:+UseZGC".to_string(),
            "-XX:+UseG1GC".to_string(),
            "-Xss1M".to_string(),
        ];
        keep_last_gc_selector(&mut args);
        assert_eq!(args, vec!["-XX:+UseG1GC".to_string(), "-Xss1M".to_string()]);

        // No GC flag at all: untouched.
        let mut args = vec!["-Xmx4G".to_string(), "-Xss1M".to_string()];
        keep_last_gc_selector(&mut args);
        assert_eq!(args, vec!["-Xmx4G".to_string(), "-Xss1M".to_string()]);

        // A single GC flag: untouched.
        let mut args = vec!["-XX:+UseZGC".to_string(), "-XX:MaxGCPauseMillis=50".to_string()];
        keep_last_gc_selector(&mut args);
        assert_eq!(args, vec!["-XX:+UseZGC".to_string(), "-XX:MaxGCPauseMillis=50".to_string()]);
    }

    /// Reproduces the `default-user-jvm` GC rules of version 26.4: ZGC is
    /// allowed on macOS/Linux and on Windows builds >= 10.0.17134, G1 on
    /// Windows builds < 10.0.17134. Exactly one GC may be selected.
    #[test]
    fn test_26_4_gc_rules_select_at_most_one_gc() {
        let zgc_rule = json!({
            "rules": [
                {"action": "allow", "os": {"name": "osx"}},
                {"action": "allow", "os": {"name": "linux"}},
                {"action": "allow", "os": {"name": "windows", "versionRange": {"min": "10.0.17134"}}}
            ],
            "value": ["-XX:+UseZGC"]
        });
        let g1_rule = json!({
            "rules": [
                {"action": "allow", "os": {"name": "windows", "versionRange": {"max": "10.0.17134"}}}
            ],
            "value": [
                "-XX:+UnlockExperimentalVMOptions",
                "-XX:+UseG1GC",
                "-XX:G1NewSizePercent=20"
            ]
        });

        let mut selected: Vec<String> = Vec::new();
        for rule in [&zgc_rule, &g1_rule] {
            if crate::mc::rules_allow(Some(&rule["rules"])) {
                if let Some(values) = rule["value"].as_array() {
                    for v in values {
                        selected.push(v.as_str().unwrap().to_string());
                    }
                }
            }
        }
        keep_last_gc_selector(&mut selected);

        let gcs: Vec<&String> = selected.iter().filter(|a| GC_FLAGS.contains(&a.as_str())).collect();
        assert!(gcs.len() <= 1, "more than one GC selected: {selected:?}");

        // On Linux the ZGC branch is the only one that matches.
        if crate::utils::current_os_name() == "linux" {
            assert!(selected.contains(&"-XX:+UseZGC".to_string()));
            assert!(!selected.contains(&"-XX:+UseG1GC".to_string()));
        }
    }

    #[test]
    fn test_arch_only_rule_does_not_match_other_arch() {
        // 26.4 carries an `arch: x86` jvm rule (32-bit only): it must not be
        // applied on a 64-bit host.
        let rule = json!({"action": "allow", "os": {"arch": "x86"}});
        let matches = rules_allow(Some(&Value::Array(vec![rule.clone()])));
        let expected = std::env::consts::ARCH == "x86";
        assert_eq!(matches, expected);
    }

    #[test]
    fn test_build_launch_args_absolute_placeholders_and_asset_index_id() {
        #[cfg(windows)]
        return;
        let dir = std::env::temp_dir().join("vlauncher_mc_test_build_args");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Fake java that only answers `-version`.
        let fake_java = dir.join("fake-java");
        fs::write(&fake_java, "#!/bin/sh\nexit 0\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&fake_java, fs::Permissions::from_mode(0o755)).unwrap();
        }

        write_version(
            &dir,
            "testver",
            &json!({
                "id": "testver",
                "mainClass": "com.example.Main",
                // No legacy `assets` field: the index id must come from
                // `assetIndex.id`.
                "assetIndex": {"id": "42"},
                "libraries": [],
                "arguments": {
                    "jvm": ["-cp", "${classpath}", "-Dlib=${library_directory}"],
                    "game": ["--assetsDir", "${assets_root}", "--assetIndex", "${assets_index_name}", "--gameDir", "${game_directory}"]
                }
            }),
        );
        fs::write(dir.join("versions/testver/testver.jar"), b"jar").unwrap();

        let params = LaunchParams {
            player_name: "Tester".to_string(),
            client_version: "testver".to_string(),
            ram_amount: "1024".to_string(),
            java_binary: fake_java.display().to_string(),
            custom_launch_args: String::new(),
            use_custom_params: false,
            working_dir: dir.clone(),
            access_token: None,
            profile_uuid: None,
            xuid: None,
        };
        let args = build_launch_args(&params, false).expect("launch args");
        assert!(args.iter().any(|a| a == &dir.join("assets").display().to_string()), "assets_root not absolute: {args:?}");
        assert!(args.iter().any(|a| a.ends_with(&dir.join("libraries").display().to_string())), "library_directory not absolute: {args:?}");
        assert!(args.iter().any(|a| a == "42"), "assetIndex.id not used: {args:?}");
        assert!(args.iter().any(|a| a == &dir.display().to_string()), "game_directory wrong: {args:?}");
        assert!(args.iter().any(|a| a == "-Xmx1024M"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_child_json_used_when_parent_missing() {
        let dir = std::env::temp_dir().join("vlauncher_mc_test_missing_parent");
        let _ = fs::remove_dir_all(&dir);
        write_version(
            &dir,
            "orphan",
            &json!({"id": "orphan", "inheritsFrom": "gone", "mainClass": "OrphanMain"}),
        );
        let merged = load_effective_version_json(&dir, "orphan").expect("child alone");
        assert_eq!(merged.get("mainClass").and_then(|v| v.as_str()), Some("OrphanMain"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_remove_spaces_noop_without_spaces() {
        let dir = std::env::temp_dir().join("vlauncher_mc_test_spaces");
        let _ = fs::remove_dir_all(&dir);
        write_version(&dir, "plain-id", &json!({"id": "plain-id"}));
        assert_eq!(remove_spaces_from_version_name(&dir, "plain-id"), "plain-id");
        assert!(dir.join("versions/plain-id/plain-id.json").exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
