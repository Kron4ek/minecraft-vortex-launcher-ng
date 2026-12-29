// Launcher profile management.
//
// A "profile" is nothing more than an alternative launcher base (working)
// directory: the launcher keeps its settings (`vortex_launcher.conf`), game
// files (`versions/`, `libraries/`, ...) and the Microsoft auth cache under
// it. The list of profiles itself lives in a dedicated configuration file
// (`vortex_launcher_profiles.conf`) that ALWAYS sits next to the launcher
// executable, so it survives working-directory switches.
//
// The built-in "Default" profile (the launcher's own directory) is not stored
// here: it is always available implicitly and is what an empty selection
// means.
use std::path::{Path, PathBuf};

use crate::config::Config;

/// File name of the profiles configuration (always next to the launcher).
pub const PROFILES_CONFIG_FILE: &str = "vortex_launcher_profiles.conf";

/// One profile: a display name and the working directory it points to.
#[derive(Clone, Debug, PartialEq)]
pub struct Profile {
    pub name: String,
    pub path: PathBuf,
}

/// The stored profile list plus the last selected profile (stored by name so
/// the selection survives reordering/removal of other profiles).
pub struct ProfilesStore {
    path: PathBuf,
    pub profiles: Vec<Profile>,
    selected: Option<String>,
}

impl ProfilesStore {
    /// Load the profiles configuration from `vortex_launcher_profiles.conf`
    /// in `launcher_dir`. A missing or malformed file simply means "no
    /// profiles"; nothing is written until the list is modified.
    pub fn load(launcher_dir: &Path) -> ProfilesStore {
        let path = launcher_dir.join(PROFILES_CONFIG_FILE);
        let config = Config::load(path.clone());
        let count = config.get_int("Count", 0).max(0) as usize;
        let mut profiles = Vec::new();
        for i in 0..count {
            let name = config.get_string(&format!("Name.{}", i), "");
            let path = config.get_string(&format!("Path.{}", i), "");
            if name.is_empty() || path.is_empty() {
                continue;
            }
            profiles.push(Profile {
                name,
                path: PathBuf::from(path),
            });
        }
        let selected = config.get_string("Selected", "");
        // Drop a stale selection whose profile no longer exists, so it is
        // not written back by the next save().
        let selected = if selected.is_empty()
            || !profiles.iter().any(|p| p.name == selected)
        {
            None
        } else {
            Some(selected)
        };
        ProfilesStore {
            path,
            profiles,
            selected,
        }
    }

    /// The stored profile currently selected by name, if any.
    pub fn selected_profile(&self) -> Option<&Profile> {
        let name = self.selected.as_deref()?;
        self.profiles.iter().find(|p| p.name == name)
    }

    /// The working directory of the selected profile, or `launcher_dir` for
    /// the built-in "Default" profile.
    pub fn selected_dir(&self, launcher_dir: &Path) -> PathBuf {
        self.selected_profile()
            .map(|p| p.path.clone())
            .unwrap_or_else(|| launcher_dir.to_path_buf())
    }

    /// Remember the selected profile (None => built-in "Default").
    pub fn set_selected(&mut self, name: Option<&str>) {
        self.selected = name.map(|s| s.to_string());
        self.save();
    }

    /// Append a profile and persist the list. Fails on a duplicate name.
    pub fn add(&mut self, name: String, path: PathBuf) -> Result<(), String> {
        if name.trim().is_empty() {
            return Err("Profile name must not be empty.".to_string());
        }
        if path.as_os_str().is_empty() {
            return Err("Profile path must not be empty.".to_string());
        }
        // "Default" is the built-in profile, never a stored one.
        if name == "Default" {
            return Err("\"Default\" is reserved for the built-in profile.".to_string());
        }
        if self.profiles.iter().any(|p| p.name == name) {
            return Err(format!("A profile named \"{}\" already exists.", name));
        }
        self.profiles.push(Profile { name, path });
        self.save();
        Ok(())
    }

    /// Remove the profile at `index`, persisting the list. If it was the
    /// selected profile the selection is cleared, so the launcher falls back
    /// to the built-in "Default" profile on the next launch.
    pub fn remove(&mut self, index: usize) -> Option<Profile> {
        if index >= self.profiles.len() {
            return None;
        }
        let removed = self.profiles.remove(index);
        if self.selected.as_deref() == Some(removed.name.as_str()) {
            self.selected = None;
        }
        self.save();
        Some(removed)
    }

    /// Persist the whole list to the profiles configuration file.
    pub fn save(&self) {
        let mut config = Config::new(self.path.clone());
        config.set_int("Count", self.profiles.len() as i32);
        for (i, p) in self.profiles.iter().enumerate() {
            config.set_string(&format!("Name.{}", i), &p.name);
            config.set_string(&format!("Path.{}", i), &p.path.to_string_lossy());
        }
        config.set_string("Selected", self.selected.as_deref().unwrap_or(""));
        config.save();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn test_profiles_round_trip_with_whitespace() {
        let dir = std::env::temp_dir().join("vlauncher_profiles_test_rt");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut store = ProfilesStore::load(&dir);
        store
            .add(
                "My Profile".to_string(),
                PathBuf::from("/tmp/my games/instance"),
            )
            .unwrap();
        store
            .add("Second".to_string(), PathBuf::from("/tmp/second"))
            .unwrap();
        store.set_selected(Some("Second"));

        // Reload from disk: everything must survive, whitespace included.
        let mut reloaded = ProfilesStore::load(&dir);
        assert_eq!(reloaded.profiles.len(), 2);
        assert_eq!(reloaded.profiles[0].name, "My Profile");
        assert_eq!(reloaded.profiles[0].path, PathBuf::from("/tmp/my games/instance"));
        assert_eq!(
            reloaded.selected_profile().map(|p| p.name.clone()),
            Some("Second".to_string())
        );
        assert_eq!(reloaded.selected_dir(&dir), PathBuf::from("/tmp/second"));

        // Removing the selected profile clears the selection => Default.
        reloaded.remove(1).unwrap();
        let after = ProfilesStore::load(&dir);
        assert_eq!(after.profiles.len(), 1);
        assert_eq!(after.selected_profile(), None);
        assert_eq!(after.selected_dir(&dir), dir);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_add_rejects_empty_and_reserved() {
        let dir = std::env::temp_dir().join("vlauncher_profiles_test_valid");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut store = ProfilesStore::load(&dir);
        assert!(store.add("".to_string(), PathBuf::from("/tmp/a")).is_err());
        assert!(store.add("  ".to_string(), PathBuf::from("/tmp/a")).is_err());
        assert!(store.add("Ok".to_string(), PathBuf::new()).is_err());
        assert!(store.add("Default".to_string(), PathBuf::from("/tmp/a")).is_err());
        assert!(store.profiles.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_duplicate_name_rejected() {
        let dir = std::env::temp_dir().join("vlauncher_profiles_test_dup");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut store = ProfilesStore::load(&dir);
        store
            .add("Dup".to_string(), PathBuf::from("/tmp/a"))
            .unwrap();
        assert!(store.add("Dup".to_string(), PathBuf::from("/tmp/b")).is_err());
        assert_eq!(store.profiles.len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }
}