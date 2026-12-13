// Launcher preferences, mirroring the PureBasic OpenPreferences API.
// Stored as a simple `key=value` INI-ish file next to the executable
// (`vortex_launcher.conf`), matching the original launcher's behaviour.
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

pub struct Config {
    path: PathBuf,
    map: HashMap<String, String>,
}

impl Config {
    /// Create an empty configuration that persists to `path`.
    pub fn new(path: PathBuf) -> Config {
        Config {
            path,
            map: HashMap::new(),
        }
    }

    /// Load (or create) the preferences file at `path`.
    pub fn load(path: PathBuf) -> Config {
        let mut map = HashMap::new();
        if let Ok(contents) = fs::read_to_string(&path) {
            for line in contents.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                    continue;
                }
                if let Some((k, v)) = line.split_once('=') {
                    map.insert(k.trim().to_string(), v.trim().to_string());
                }
            }
        }
        Config { path, map }
    }

    /// Whether a key is present in the configuration.
    pub fn map_contains(&self, key: &str) -> bool {
        self.map.contains_key(key)
    }

    pub fn get_string(&self, key: &str, default: &str) -> String {
        self.map
            .get(key)
            .cloned()
            .unwrap_or_else(|| default.to_string())
    }

    pub fn get_int(&self, key: &str, default: i32) -> i32 {
        self.map
            .get(key)
            .and_then(|v| v.trim().parse::<i32>().ok())
            .unwrap_or(default)
    }

    pub fn set_string(&mut self, key: &str, value: &str) {
        self.map.insert(key.to_string(), value.to_string());
    }

    pub fn set_int(&mut self, key: &str, value: i32) {
        self.map.insert(key.to_string(), value.to_string());
    }

    /// Persist all values back to disk.
    pub fn save(&self) {
        let mut out = String::new();
        let mut keys: Vec<&String> = self.map.keys().collect();
        keys.sort();
        for k in keys {
            out.push_str(k);
            out.push('=');
            out.push_str(&self.map[k]);
            out.push('\n');
        }
        if let Some(parent) = self.path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(&self.path, out);
    }
}

