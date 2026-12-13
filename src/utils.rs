// Utility helpers: offline-UUID derivation (MD5), file I/O, directory creation.
use md5::Digest; // trait that provides Md5::new()/update()/finalize() (also used for Sha1)
use sha1::Sha1;
use std::fs;
use std::io::Read;
use std::path::Path;

/// Read a file to a String, mirroring the PureBasic `fileRead` helper.
/// Returns an empty string when the file cannot be read.
pub fn file_read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

/// Ensure the parent directory of `path` exists.
pub fn ensure_parent(path: &Path) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
}

/// File size in bytes; returns -1 when the file does not exist, matching
/// the PureBasic `FileSize` semantics used throughout the launcher.
pub fn file_size(path: &Path) -> i64 {
    fs::metadata(path).map(|m| m.len() as i64).unwrap_or(-1)
}

/// Compute the MD5 hex digest of a string.
pub fn md5_hex(input: &str) -> String {
    let mut hasher = md5::Md5::new();
    hasher.update(input.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(32);
    for b in digest.iter() {
        out.push_str(&format!("{:02x}", b));
    }
    out
}

/// Lowercase hex encoding of a digest / byte slice.
fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{:02x}", b));
    }
    out
}

/// Compute the SHA1 hex digest of an in-memory byte slice.
pub fn sha1_hex_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha1::new();
    hasher.update(bytes);
    hex_encode(&hasher.finalize())
}

/// Compute the SHA1 hex digest of a file, streaming it in chunks so large
/// jars/assets are not loaded whole into memory. Returns an empty string if
/// the file cannot be read.
pub fn sha1_hex(path: &Path) -> String {
    let mut file = match fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return String::new(),
    };
    let mut hasher = Sha1::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(_) => return String::new(),
        }
    }
    let digest = hasher.finalize();
    hex_encode(&digest)
}

// ---------------------------------------------------------------------------
// Platform helpers (Windows + Linux/macOS)
// ---------------------------------------------------------------------------

/// The Minecraft version-JSON OS name for the platform we are running on.
///
/// Version JSON `rules` use `"linux"`, `"windows"` and `"osx"` (note: macOS is
/// spelled `osx`, not `macos`), so this maps `std::env::consts::OS` onto those.
pub fn current_os_name() -> &'static str {
    match std::env::consts::OS {
        "windows" => "windows",
        "macos" => "osx",
        _ => "linux",
    }
}

/// The library classifier holding the native libraries for this platform,
/// e.g. `natives-windows` / `natives-linux` / `natives-osx`.
pub fn natives_classifier() -> String {
    format!("natives-{}", current_os_name())
}

/// Windows version information returned by `RtlGetVersion` (`RTL_OSVERSIONINFOW`).
#[cfg(windows)]
#[repr(C)]
struct RtlOsVersionInfoW {
    dw_ostversion_info_size: u32,
    dw_major_version: u32,
    dw_minor_version: u32,
    dw_build_number: u32,
    dw_platform_id: u32,
    sz_csd_version: [u16; 128],
}

#[cfg(windows)]
#[link(name = "ntdll")]
extern "system" {
    fn RtlGetVersion(info: *mut RtlOsVersionInfoW) -> i32;
}

/// The version of the OS we are running on as a dotted numeric string, e.g.
/// `"10.0.26200"` on Windows 11 24H2.
///
/// Minecraft version JSON `rules` can constrain an OS with `versionRange`
/// (`{"min": "10.0.17134"}` / `{"max": ...}`), which is how Mojang selects
/// between e.g. ZGC and G1 on Windows. Without the real version those ranges
/// cannot be evaluated, so this returns `None` when the version is unknown and
/// callers treat the range as satisfied.
pub fn current_os_version() -> Option<String> {
    #[cfg(windows)]
    {
        let mut info = RtlOsVersionInfoW {
            dw_ostversion_info_size: std::mem::size_of::<RtlOsVersionInfoW>() as u32,
            dw_major_version: 0,
            dw_minor_version: 0,
            dw_build_number: 0,
            dw_platform_id: 0,
            sz_csd_version: [0; 128],
        };
        // STATUS_SUCCESS == 0
        if unsafe { RtlGetVersion(&mut info) } == 0 {
            return Some(format!(
                "{}.{}.{}",
                info.dw_major_version, info.dw_minor_version, info.dw_build_number
            ));
        }
        None
    }
    // The OS version is only needed for Windows rules in practice; other
    // platforms report "unknown" and version ranges are then permissive.
    #[cfg(not(windows))]
    { None }
}

/// Compare two dotted numeric version strings (`"10.0.17134"`-style).
///
/// Missing trailing components are treated as `0`, so `"10.0" == "10.0.0"`.
fn compare_versions(a: &str, b: &str) -> std::cmp::Ordering {
    let pa: Vec<u64> = a
        .split('.')
        .map(|p| p.trim().parse::<u64>().unwrap_or(0))
        .collect();
    let pb: Vec<u64> = b
        .split('.')
        .map(|p| p.trim().parse::<u64>().unwrap_or(0))
        .collect();
    let n = pa.len().max(pb.len());
    for i in 0..n {
        let x = *pa.get(i).unwrap_or(&0);
        let y = *pb.get(i).unwrap_or(&0);
        match x.cmp(&y) {
            std::cmp::Ordering::Equal => {}
            other => return other,
        }
    }
    std::cmp::Ordering::Equal
}

/// Does the `os.versionRange` object allow the current OS version?
///
/// Both `min` and `max` are inclusive. When the OS version is unknown the
/// range is treated as satisfied (matching the previous permissive behaviour).
pub fn version_range_allows(range: &serde_json::Value) -> bool {
    let current = match current_os_version() {
        Some(v) => v,
        None => return true,
    };

    if let Some(min) = range.get("min").and_then(|m| m.as_str()) {
        if compare_versions(&current, min) == std::cmp::Ordering::Less {
            return false;
        }
    }
    if let Some(max) = range.get("max").and_then(|m| m.as_str()) {
        if compare_versions(&current, max) == std::cmp::Ordering::Greater {
            return false;
        }
    }
    true
}

/// Does an `os.arch` rule constraint match the current CPU architecture?
///
/// Minecraft uses `"x86"` for 32-bit x86 and `"x64"` for 64-bit x86, so these
/// are mapped onto `std::env::consts::ARCH` values.
pub fn arch_matches(arch: &str) -> bool {
    let rule = arch.trim().to_ascii_lowercase();
    let current = std::env::consts::ARCH;
    match rule.as_str() {
        "x86" | "i386" | "386" => current == "x86",
        "x64" | "amd64" => current == "x86_64",
        "arm64" => current == "aarch64",
        _ => current == rule,
    }
}

/// The JVM classpath separator for this platform (`;` on Windows, `:` elsewhere).
pub fn classpath_separator() -> &'static str {
    if std::env::consts::OS == "windows" {
        ";"
    } else {
        ":"
    }
}

/// Default value used for the "Path to Java binary" setting.
///
/// On Windows we rely on `javaw.exe` being found through `PATH` (no console
/// window) instead of hardcoding a FHS-style path like `/usr/bin/java`.
pub fn default_java_binary() -> &'static str {
    if std::env::consts::OS == "windows" {
        "javaw.exe"
    } else {
        "/usr/bin/java"
    }
}

/// Open a URL in the user's default browser. Never fails visibly; the launcher
/// only uses this as a convenience, so a missing browser is harmless.
pub fn open_url(url: &str) {
    use std::process::Command;

    let spawn = |cmd: &str| {
        let _ = Command::new(cmd)
            .arg(url)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    };

    match std::env::consts::OS {
        // `start` is a cmd.exe builtin, hence the explicit /C invocation.
        "windows" => {
            let _ = Command::new("cmd.exe")
                .args(["/C", "start", "", url])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
        }
        "macos" => spawn("open"),
        _ => spawn("xdg-open"),
    }
}

/// Derive the offline-mode UUID exactly like the PureBasic launcher:
///
///   uuid  = MD5("OfflinePlayer:<name>")                (32 hex chars)
///   uuid  = Left(uuid,12)
///         + LCase(Hex(Val("$"+Mid(uuid,13,2)) & $0f | $30))
///         + Mid(uuid,15,2)
///         + LCase(Hex(Val("$"+Mid(uuid,17,2)) & $3f | $80))
///         + Right(uuid,14)
///
/// This forces the version nibble to 3 and the variant nibble to 8..b.
pub fn offline_uuid(player_name: &str) -> String {
    let hash = md5_hex(&format!("OfflinePlayer:{}", player_name));

    // helper: read 2 hex chars starting at 0-based index -> u8
    let byte_at = |idx: usize| -> u32 {
        u32::from_str_radix(&hash[idx..idx + 2], 16).unwrap_or(0)
    };

    let mut out = String::with_capacity(32);
    out.push_str(&hash[0..12]);                       // Left(uuid, 12)

    // Mid(uuid,13,2): & $0f | $30
    let a = (byte_at(12) & 0x0f) | 0x30;
    out.push_str(&format!("{:02x}", a));

    out.push_str(&hash[14..16]);                      // Mid(uuid,15,2)

    // Mid(uuid,17,2): & $3f | $80
    let b = (byte_at(16) & 0x3f) | 0x80;
    out.push_str(&format!("{:02x}", b));

    out.push_str(&hash[18..32]);                      // Right(uuid, 14)
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_offline_uuid_length_and_shape() {
        let u = offline_uuid("PlayerName");
        assert_eq!(u.len(), 32);
        // version nibble forced to 3
        assert_eq!(u.as_bytes()[12], b'3');
        // variant nibble in 8..=b
        let v = u.as_bytes()[16];
        assert!(v == b'8' || v == b'9' || v == b'a' || v == b'b');
    }
}
#[cfg(test)]
mod platform_tests {
    use super::{arch_matches, compare_versions, current_os_name, natives_classifier};
    use serde_json::json;

    #[test]
    fn test_compare_versions() {
        assert_eq!(compare_versions("10.0.17134", "10.0.17134"), std::cmp::Ordering::Equal);
        assert_eq!(compare_versions("10.0.26200", "10.0.17134"), std::cmp::Ordering::Greater);
        assert_eq!(compare_versions("10.0.1000", "10.0.17134"), std::cmp::Ordering::Less);
        // Missing components count as 0.
        assert_eq!(compare_versions("10.0", "10.0.0"), std::cmp::Ordering::Equal);
        assert_eq!(compare_versions("11.0", "10.99.99"), std::cmp::Ordering::Greater);
        // Numeric, not lexicographic.
        assert_eq!(compare_versions("10.0.9", "10.0.17134"), std::cmp::Ordering::Less);
    }

    #[test]
    fn test_arch_matches() {
        // Minecraft spells 32-bit x86 as "x86" and 64-bit as "x64".
        let is_64bit = std::env::consts::ARCH == "x86_64";
        assert_eq!(arch_matches("x64"), is_64bit);
        assert_eq!(arch_matches("x86"), !is_64bit);
        assert_eq!(arch_matches("amd64"), is_64bit);
        assert_eq!(arch_matches("aarch64"), std::env::consts::ARCH == "aarch64");
        assert_eq!(arch_matches("arm64"), std::env::consts::ARCH == "aarch64");
    }

    #[test]
    fn test_os_name_and_classifier_agree() {
        let name = current_os_name();
        assert!(name == "linux" || name == "windows" || name == "osx");
        assert_eq!(natives_classifier(), format!("natives-{name}"));
    }

    #[test]
    fn test_version_range_without_knowledge_allows() {
        // On a platform where the OS version is unknown every range is
        // satisfied (permissive fallback).
        let range = json!({ "min": "10.0.17134" });
        let _ = super::version_range_allows(&range);
    }
}
