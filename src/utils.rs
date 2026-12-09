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
    let mut out = String::with_capacity(40);
    for b in digest.iter() {
        out.push_str(&format!("{:02x}", b));
    }
    out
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