// Vortex Minecraft Launcher NG

// On Windows, build as a GUI-subsystem executable: launching it from
// Explorer then does not allocate a console window behind the GUI. When
// run from an existing console (cmd/PowerShell/terminal), the process
// inherits that console, so CLI mode keeps printing to it as before.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod auth;
mod config;
mod download;
mod mc;
mod profiles;
mod runtime;
mod utils;

use auth::{Account, LoginState, Phase};
use config::Config;
use eframe::egui;
use mc::{DownloadEntry, LaunchParams};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const LAUNCHER_VERSION: &str = "1.2.1";
pub const LAUNCHER_DEVELOPER: &str = "Kron4ek";

const VERSION_MANIFEST_URL: &str =
    "https://launchermeta.mojang.com/mc/game/version_manifest.json";

/// Number of parallel download workers. Downloads are always multithreaded;
/// this is intentionally a compile-time constant, not a user option.
const DOWNLOAD_THREADS: usize = 20;

// Minimum main-window inner size (width, height). Chosen large enough that the
// biggest nested window (Settings, including its title bar and borders) always
// fits inside the main window, so nested windows are never cropped. Adjust
// these if a nested window ever grows taller/wider than the main window can be.
const MIN_WINDOW_WIDTH: f32 = 370.0;
const MIN_WINDOW_HEIGHT: f32 = 330.0;

/// Initial width of the Settings window. The window is resizable, so this is
/// only the starting size; widgets size themselves from `ui.available_width()`
/// and stretch to fill whatever width the window currently has.
const SETTINGS_WIDTH: f32 = 300.0;

/// Width of the "Browse" button next to the Java path field (fixed).
const BROWSE_BUTTON_WIDTH: f32 = 70.0;

/// Horizontal margin a [`egui::TextEdit`] adds on top of its `desired_width`
/// (egui's default `Margin::symmetric(4.0, 2.0)` sums to 8px horizontally).
/// When a text field shares a row with other widgets, this must be subtracted
/// from the computed field width so the row fills the window width exactly
/// instead of overflowing (and growing the window) by 8px every frame.
const TEXT_EDIT_MARGIN_X: f32 = 8.0;

/// Initial width of the Profile manager and Add profile windows. Both are
/// resizable; this is only the starting size and widgets adapt to it.
const PROFILE_MANAGER_WIDTH: f32 = 280.0;

/// Initial height of the Profile manager window (the profile list fills the
/// space above the Select/Add/Remove buttons and scrolls when it overflows).
const PROFILE_MANAGER_HEIGHT: f32 = 250.0;

/// Directory the launcher resolves all relative paths against: the directory
/// containing the executable (mirrors the original's SetCurrentDirectory()).
fn launcher_working_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

// ---------------------------------------------------------------------------
// App state
// ---------------------------------------------------------------------------

struct ManifestVersion {
    id: String,
    version_type: String,
    url: String,
}

struct VLauncher {
    working_dir: PathBuf,
    config: Config,
    /// The profile list (stored next to the executable, never in the working
    /// directory).
    profiles: profiles::ProfilesStore,

    // main window inputs
    player_name: String,
    ram_amount: String,
    versions: Vec<String>,
    selected_version: usize,

    // dialogs
    show_settings: bool,
    show_profile_manager: bool,
    show_add_profile: bool,
    show_downloader: bool,
    show_progress: bool,
    message: Option<(String, String)>,

    // settings fields
    launch_args: String,
    java_path: String,
    download_missing_libs: bool,
    save_launch_string: bool,
    use_custom_java: bool,
    use_custom_params: bool,
    keep_launcher_open: bool,

    // profile manager state (index into the displayed list; 0 = Default)
    profile_manager_selected: usize,
    // "Add profile" dialog fields
    new_profile_name: String,
    new_profile_path: String,

    // downloader state
    manifest_versions: Vec<ManifestVersion>,
    show_all_versions: bool,
    redownload_all: bool,
    selected_manifest_version: usize,
    downloader_busy: bool,

    // progress
    progress: Arc<Mutex<download::DownloadProgress>>,
    progress_version: String,
    download_active: bool,

    // set when launcher_profiles.json changed -> force library re-download
    force_download_missing_libraries: bool,

    // Microsoft account session + login flow state
    auth: Arc<Mutex<auth::AuthManager>>,
    logged_in: Option<Account>,
    login_state: Arc<Mutex<LoginState>>,
    login_cancel: Arc<AtomicBool>,
    login_active: bool,
    show_login: bool,
}

impl VLauncher {
    fn new() -> Self {
        std::env::remove_var("_JAVA_OPTIONS");

        // The profiles configuration always lives next to the executable,
        // independent of the working directory the profiles point at.
        let launcher_dir = launcher_working_dir();
        let profiles = profiles::ProfilesStore::load(&launcher_dir);

        let mut slf = VLauncher {
            working_dir: launcher_dir.clone(),
            config: Config::load(launcher_dir.join("vortex_launcher.conf")),
            profiles,
            player_name: String::new(),
            ram_amount: String::new(),
            versions: Vec::new(),
            selected_version: 0,
            show_settings: false,
            show_profile_manager: false,
            show_add_profile: false,
            show_downloader: false,
            show_progress: false,
            message: None,
            launch_args: String::new(),
            java_path: String::new(),
            download_missing_libs: true,
            save_launch_string: false,
            use_custom_java: false,
            use_custom_params: false,
            keep_launcher_open: false,
            profile_manager_selected: 0,
            new_profile_name: String::new(),
            new_profile_path: String::new(),
            manifest_versions: Vec::new(),
            show_all_versions: false,
            redownload_all: false,
            selected_manifest_version: 0,
            downloader_busy: false,
            progress: Arc::new(Mutex::new(download::DownloadProgress::default())),
            progress_version: String::new(),
            download_active: false,
            force_download_missing_libraries: false,
            auth: Arc::new(Mutex::new(auth::AuthManager::new(&launcher_dir))),
            logged_in: None,
            login_state: Arc::new(Mutex::new(LoginState::default())),
            login_cancel: Arc::new(AtomicBool::new(false)),
            login_active: false,
            show_login: false,
        };

        // Apply the last selected profile (the built-in "Default" profile =>
        // the launcher's own directory) so it is used from the very first
        // frame, exactly like the original's SetCurrentDirectory().
        let dir = slf.profiles.selected_dir(&launcher_dir);
        let _ = std::fs::create_dir_all(&dir);
        slf.set_working_dir(dir);

        slf
    }

    /// (Re)initialise all working-directory-dependent state: the process CWD
    /// (download paths are relative and resolve against it), the settings file
    /// (`vortex_launcher.conf`), `launcher_profiles.json`, the installed
    /// versions list, the player name, the Microsoft auth cache (which also
    /// lives inside the working directory) and every settings field. Called at
    /// startup and whenever the active profile is switched.
    fn set_working_dir(&mut self, dir: PathBuf) {
        self.working_dir = dir;
        // A login started for the previous directory writes into the old
        // auth cache; cancel it so it cannot overwrite this directory's
        // session when it finishes.
        self.login_cancel.store(true, Ordering::SeqCst);
        self.login_active = false;
        self.show_login = false;
        self.downloader_busy = false;
        self.show_downloader = false;
        self.show_progress = false;
        // Mirror the original launcher's SetCurrentDirectory(): many download
        // and resource paths are relative, so they must resolve against the
        // working directory regardless of where the app was started from.
        let _ = std::env::set_current_dir(&self.working_dir);

        self.config = Config::load(self.working_dir.join("vortex_launcher.conf"));
        self.force_download_missing_libraries =
            mc::generate_profile_json(&self.working_dir, &mut self.config);

        self.versions = mc::find_installed_versions(&self.working_dir);
        self.selected_version = 0;

        self.player_name = self.config.get_string("Name", "PlayerName");

        // Restore the cached Microsoft account session of THIS working
        // directory (the auth cache is per-profile) so the user does not have
        // to sign in again.
        self.auth = Arc::new(Mutex::new(auth::AuthManager::new(&self.working_dir)));
        self.logged_in = self
            .auth
            .lock()
            .map(|m| m.cached_account())
            .ok()
            .flatten();

        // When signed in and no custom player name was saved yet, use the
        // Microsoft account name as the default.
        if let Some(acc) = &self.logged_in.clone() {
            if !self.config.map_contains("Name") && !acc.username.is_empty() {
                self.player_name = acc.username.clone();
            }
        }

        // Restore previously chosen version if still installed.
        let chosen = self.config.get_string("ChosenVer", "");
        if !chosen.is_empty() {
            if let Some(pos) = self.versions.iter().position(|v| v == &chosen) {
                self.selected_version = pos;
            }
        }

        self.load_settings_from_config();
    }

    /// Switch the launcher to `profile` (`None` => the built-in "Default"
    /// profile, i.e. the launcher's own directory). Creates the directory if
    /// needed, reloads every working-directory-dependent state, remembers the
    /// selection for the next launch and refreshes the GUI state.
    fn switch_profile(&mut self, profile: Option<&profiles::Profile>) {
        let dir = match profile {
            Some(p) => p.path.clone(),
            None => launcher_working_dir(),
        };
        let _ = std::fs::create_dir_all(&dir);
        self.set_working_dir(dir);

        self.profiles
            .set_selected(profile.map(|p| p.name.as_str()));
        // Keep the profile-manager highlight in sync (index 0 = Default).
        self.profile_manager_selected = match profile {
            None => 0,
            Some(p) => self
                .profiles
                .profiles
                .iter()
                .position(|x| x.name == p.name)
                .map(|i| i + 1)
                .unwrap_or(0),
        };
    }

    fn load_settings_from_config(&mut self) {
        self.launch_args = self.config.get_string(
            "LaunchArguments",
            "-Xss1M -XX:+UnlockExperimentalVMOptions -XX:+UseG1GC -XX:G1NewSizePercent=20 -XX:G1ReservePercent=20 -XX:MaxGCPauseMillis=50 -XX:G1HeapRegionSize=32M",
        );
        // On Windows this defaults to `javaw.exe`, which is resolved through
        // PATH; elsewhere it defaults to the usual FHS location.
        self.java_path =
            self.config.get_string("JavaPath", utils::default_java_binary());
        self.ram_amount = self.config.get_string("Ram", "4000");
        self.download_missing_libs = self.config.get_int("DownloadMissingLibs", 1) != 0;
        self.save_launch_string = self.config.get_int("SaveLaunchString", 0) != 0;
        self.use_custom_java = self.config.get_int("UseCustomJava", 0) != 0;
        self.use_custom_params = self.config.get_int("UseCustomParameters", 0) != 0;
        self.keep_launcher_open = self.config.get_int("KeepLauncherOpen", 0) != 0;
        self.show_all_versions = self.config.get_int("ShowAllVersions", 0) != 0;
        self.redownload_all = self.config.get_int("RedownloadFiles", 0) != 0;
    }

    fn save_settings_to_config(&mut self) {
        self.config.set_string("Ram", &self.ram_amount);
        self.config.set_int("DownloadMissingLibs", self.download_missing_libs as i32);
        self.config.set_int("SaveLaunchString", self.save_launch_string as i32);
        self.config.set_int("UseCustomJava", self.use_custom_java as i32);
        self.config.set_int("UseCustomParameters", self.use_custom_params as i32);
        self.config.set_int("KeepLauncherOpen", self.keep_launcher_open as i32);
        if self.use_custom_java {
            self.config.set_string("JavaPath", &self.java_path);
        }
        if self.use_custom_params {
            self.config.set_string("LaunchArguments", &self.launch_args);
        }
        self.config.save();
    }

    // ------------------------------------------------------------------
    // Play
    // ------------------------------------------------------------------
    /// Core launch logic shared by the GUI and the CLI.
    ///
    /// Returns `Ok(Some(warning))` when the game was launched with a warning,
    /// `Ok(None)` on a clean launch, or `Err(message)` on a validation/build/
    /// spawn error.
    fn play(&mut self) -> Result<Option<String>, String> {
        // If signed in, make sure the session is still valid; renew it
        // silently from the cached refresh token when possible so the user
        // never has to sign in again just because a token expired.
        if self.logged_in.is_some() {
            let refreshed = self
                .auth
                .lock()
                .ok()
                .and_then(|mut mgr| mgr.silent_reauth());
            // silent_reauth returns None when the session (and its refresh
            // token) expired: fall back to offline mode instead of launching
            // with the stale access token.
            self.logged_in = refreshed;
        }

        let ram_amount = self.ram_amount.trim().to_string();
        let mut client_version = self
            .versions
            .get(self.selected_version)
            .cloned()
            .unwrap_or_default();
        let mut player_name = self.player_name.trim().to_string();

        // Version names with spaces are renamed (mirrors original).
        if client_version.contains(' ') {
            client_version = mc::remove_spaces_from_version_name(&self.working_dir, &client_version);
            // Keep the combo-box list in sync with the rename.
            if let Some(slot) = self.versions.get_mut(self.selected_version) {
                if *slot != client_version {
                    *slot = client_version.clone();
                }
            }
        }
        if player_name.contains(' ') {
            player_name = player_name.replace(' ', "");
        }

        let download_missing_libraries =
            self.download_missing_libs || self.force_download_missing_libraries;

        // Java selection, in priority order:
        //  1. "Use custom Java" -> the configured path always wins;
        //  2. the Java runtime named by the version JSON
        //     (`javaVersion.component`, falling back to `jre-legacy` when
        //     neither the version nor its `inheritsFrom` ancestors name one),
        //     when it has been downloaded to `runtime/<component>/`;
        //  3. the system Java: `javaw.exe` through PATH on Windows, `java`
        //     elsewhere.
        let java_binary = if self.use_custom_java && !self.java_path.is_empty() {
            self.java_path.clone()
        } else {
            mc::runtime_java_binary(&self.working_dir, &client_version)
                .unwrap_or_else(system_java_binary)
        };

        // RAM must be a non-negative integer; anything else is treated as
        // missing so we never build an invalid `-Xmx<garbage>M` argument.
        let ram_parsed = ram_amount.parse::<i64>().ok();
        let ram_valid = ram_parsed.map(|v| v >= 0).unwrap_or(false);

        // Validation (mirrors original ordering).
        if !ram_valid || player_name.chars().count() < 3 {
            if player_name.is_empty() {
                return Err("Enter your desired name.".to_string());
            } else if !ram_valid {
                return Err("Enter RAM amount.".to_string());
            } else {
                return Err("Name is too short! Minimum length is 3.".to_string());
            }
        }

        let mut ram_final = ram_amount.clone();
        let mut warning: Option<String> = None;
        if ram_parsed.unwrap_or(0) < 350 {
            ram_final = "350".to_string();
            warning = Some(
                "You allocated too low amount of memory!\n\nAllocated memory set to 350 MB to prevent crashes.".to_string(),
            );
        }

        self.config.set_string("Name", &player_name);
        self.config.set_string("Ram", &ram_final);
        self.config.set_string("ChosenVer", &client_version);
        self.config.save();

        // The user's custom launch arguments are passed through; whether they
        // are actually used (vs. the version JSON's own arguments) is decided
        // inside build_launch_args based on `use_custom_params`.
        let params = LaunchParams {
            player_name: player_name.clone(),
            client_version: client_version.clone(),
            ram_amount: ram_final.clone(),
            java_binary: java_binary.clone(),
            custom_launch_args: self.launch_args.clone(),
            use_custom_params: self.use_custom_params,
            working_dir: self.working_dir.clone(),
            // Microsoft account session (None => offline mode).
            access_token: self.logged_in.as_ref().map(|a| a.access_token.clone()),
            profile_uuid: self.logged_in.as_ref().map(|a| a.uuid.clone()),
            xuid: self.logged_in.as_ref().map(|a| a.xuid.clone()),
        };

        let args = mc::build_launch_args(&params, download_missing_libraries)?;

        let mut cmd = std::process::Command::new(&params.java_binary);
        cmd.args(&args).current_dir(&self.working_dir);
        cmd.env_remove("_JAVA_OPTIONS");

        match cmd.spawn() {
            Ok(_child) => {
                if self.save_launch_string {
                    // Quote each argument so arguments containing spaces
                    // (e.g. `-Dfoo=bar baz`) survive re-parsing of the saved
                    // string by a shell.
                    let mut line = params.java_binary.clone();
                    for arg in &args {
                        line.push(' ');
                        line.push_str(&shell_quote_arg(arg));
                    }
                    let _ = std::fs::write(self.working_dir.join("launch_string.txt"), line);
                }
            }
            Err(e) => return Err(format!("Failed to launch: {}", e)),
        }

        Ok(warning)
    }

    /// GUI wrapper around `play`: shows the resulting message in a dialog and
    /// closes the window after launching (unless "Keep the launcher open" is
    /// set).
    fn do_play(&mut self, ctx: &egui::Context) {
        match self.play() {
            Ok(warning) => {
                if let Some(w) = warning {
                    // Keep the window open so the warning is actually seen.
                    self.message = Some(("Warning".to_string(), w));
                } else if !self.keep_launcher_open {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
            Err(msg) => self.message = Some(("Error".to_string(), msg)),
        }
    }

    // ------------------------------------------------------------------
    // Microsoft account login / logout
    // ------------------------------------------------------------------

    /// Kick off the Microsoft login flow on a background thread so the GUI
    /// stays responsive while the device code is being polled.
    fn start_login(&mut self) {
        self.login_active = true;
        self.show_login = true;
        self.login_cancel.store(false, Ordering::SeqCst);
        *self.login_state.lock().unwrap() = LoginState::default();

        let manager = self.auth.clone();
        let state = self.login_state.clone();
        let cancel = self.login_cancel.clone();
        std::thread::spawn(move || {
            let final_state = auth::perform_login(&manager, &state, &cancel);
            if let Ok(mut st) = state.lock() {
                *st = final_state;
            }
        });
    }

    fn do_logout(&mut self) {
        if let Ok(mut mgr) = self.auth.lock() {
            mgr.logout();
        }
        self.logged_in = None;
        self.message = Some((
            "Logged out".to_string(),
            "You have been logged out of your Microsoft account.".to_string(),
        ));
    }

    /// Consume the finished login state, if any (called every frame).
    fn poll_login_state(&mut self, ctx: &egui::Context) {
        let snapshot = self.login_state.lock().map(|s| s.phase.clone()).ok();
        let account = self
            .login_state
            .lock()
            .ok()
            .and_then(|mut s| s.account.take());

        let finished = matches!(
            snapshot,
            Some(Phase::Done) | Some(Phase::Cancelled) | Some(Phase::Failed)
        );
        if !finished {
            ctx.request_repaint_after(Duration::from_millis(250));
            return;
        }

        match snapshot {
            Some(Phase::Done) => {
                if let Some(acc) = account {
                    self.logged_in = Some(acc.clone());
                    if !acc.username.is_empty() {
                        self.player_name = acc.username.clone();
                        self.config.set_string("Name", &acc.username);
                        self.config.save();
                    }
                }
                // Fall back to a fresh cached-account lookup in case the
                // account data was not carried through.
                if self.logged_in.is_none() {
                    if let Ok(mgr) = self.auth.lock() {
                        self.logged_in = mgr.cached_account();
                    }
                }
            }
            Some(Phase::Failed) => {
                let err = self
                    .login_state
                    .lock()
                    .ok()
                    .and_then(|s| s.error.clone())
                    .unwrap_or_else(|| "Login failed.".to_string());
                self.message = Some(("Login Error".to_string(), err));
            }
            _ => {}
        }
        self.login_active = false;
        self.show_login = false;
    }

    // ------------------------------------------------------------------
    // Downloader
    // ------------------------------------------------------------------
    fn open_downloader(&mut self) {
        match download::http_get(VERSION_MANIFEST_URL) {
            Some(text) => {
                match serde_json::from_str::<Value>(&text) {
                    Ok(json) => {
                        self.manifest_versions = extract_manifest_versions(&json);
                        self.selected_manifest_version = 0;
                        self.show_downloader = true;
                        self.downloader_busy = false;
                    }
                    Err(_) => {
                        self.message = Some((
                            "Download Error".into(),
                            "Failed to parse version manifest.".into(),
                        ));
                    }
                }
            }
            None => {
                self.message = Some((
                    "Download Error".into(),
                    "Seems like you have no internet connection".into(),
                ));
            }
        }
    }

    fn filtered_manifest_versions(&self) -> Vec<&ManifestVersion> {
        self.manifest_versions
            .iter()
            .filter(|v| self.show_all_versions || v.version_type == "release")
            .collect()
    }

    fn start_download(&mut self) {
        if self.downloader_busy || self.download_active {
            return;
        }
        let list: Vec<&ManifestVersion> = self.filtered_manifest_versions();
        let version = match list.get(self.selected_manifest_version) {
            Some(v) => v.id.clone(),
            None => return,
        };
        let url = list.get(self.selected_manifest_version).unwrap().url.clone();

        // Create versions dir and download the version json.
        let _ = std::fs::create_dir_all(self.working_dir.join("versions").join(&version));
        let json_path = self
            .working_dir
            .join("versions")
            .join(&version)
            .join(format!("{}.json", version));

        match download::http_get(&url) {
            Some(text) => {
                let _ = std::fs::write(&json_path, &text);
                let (entries, runtime_warning) = self.build_download_list(&version, &text);
                if let Some(w) = runtime_warning {
                    self.message = Some(("Warning".to_string(), w));
                }
                self.launch_download(entries, &version);
            }
            None => {
                self.message = Some((
                    "Download Error".into(),
                    "Seems like you have no internet connection!".into(),
                ));
            }
        }
    }

    /// Build the full list of files to download for a version.
    ///
    /// Returns the download entries plus an optional warning describing a
    /// problem that did not stop the download (currently: the Java runtime
    /// required by the version could not be fetched).
    fn build_download_list(
        &self,
        version: &str,
        version_json_text: &str,
    ) -> (Vec<DownloadEntry>, Option<String>) {
        let mut entries: Vec<DownloadEntry> = Vec::new();
        // Use the fully resolved (recursive inheritsFrom-merged) version JSON
        // so that mod-loader versions (Fabric/Forge/OptiFine) also download
        // the parent vanilla version's libraries and assets. The child JSON
        // has already been written to disk by `start_download`.
        let json: Value = mc::load_effective_version_json(&self.working_dir, version)
            .unwrap_or_else(|| serde_json::from_str(version_json_text).unwrap_or_default());

        // Asset index id: legacy `assets` field, else `assetIndex.id`
        // (modern JSONs may omit the former).
        let mut assets_index = json
            .get("assets")
            .and_then(|a| a.as_str())
            .unwrap_or("")
            .to_string();
        if assets_index.is_empty() {
            assets_index = json
                .get("assetIndex")
                .and_then(|a| a.get("id"))
                .and_then(|i| i.as_str())
                .unwrap_or("")
                .to_string();
        }
        if let Some(asset_index_obj) = json.get("assetIndex") {
            if assets_index.is_empty() {
                // No usable index name (and no assetIndex URL target): the
                // block below would write to `assets/indexes/.json`.
                // Skip it; the client jar/libraries are still downloaded.
            } else {
            let asset_url = asset_index_obj
                .get("url")
                .and_then(|u| u.as_str())
                .unwrap_or("")
                .to_string();
            let asset_sha1 = asset_index_obj
                .get("sha1")
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .to_string();
            if !asset_url.is_empty() {
                let idx_path = format!("assets/indexes/{}.json", assets_index);
                let idx_path_obj = std::path::Path::new(&idx_path);
                // Download, then verify against the SHA1 recorded in the
                // version JSON. Retry once if the hash does not match.
                for _ in 0..2 {
                    if !download::http_download_to(&asset_url, &idx_path) {
                        continue;
                    }
                    if asset_sha1.is_empty() || utils::sha1_hex(idx_path_obj) == asset_sha1 {
                        break;
                    }
                }
            }

            // Logging config.
            if let Some(file) = json
                .get("logging")
                .and_then(|l| l.get("client"))
                .and_then(|c| c.get("file"))
            {
                let id = file.get("id").and_then(|i| i.as_str()).unwrap_or("");
                let u = file.get("url").and_then(|u| u.as_str()).unwrap_or("");
                let size = file.get("size").and_then(|s| s.as_i64()).unwrap_or(0);
                let sha1 = file.get("sha1").and_then(|s| s.as_str()).unwrap_or("");
                if !u.is_empty() && !id.is_empty() {
                    entries.push(DownloadEntry {
                        url: u.to_string(),
                        path: format!("assets/log_configs/{}", id),
                        size,
                        hash: sha1.to_string(),
                        ..Default::default()
                    });
                }
            }

            // Asset objects.
            if let Ok(idx_text) = std::fs::read_to_string(
                self.working_dir.join("assets").join("indexes").join(format!("{}.json", assets_index)),
            ) {
                if let Ok(idx_json) = serde_json::from_str::<Value>(&idx_text) {
                    if let Some(objects) = idx_json.get("objects").and_then(|o| o.as_object()) {
                        for (_name, obj) in objects {
                            let hash = obj.get("hash").and_then(|h| h.as_str()).unwrap_or("");
                            let size = obj.get("size").and_then(|s| s.as_i64()).unwrap_or(0);
                            if hash.len() < 2 {
                                continue;
                            }
                            entries.push(DownloadEntry {
                                url: format!(
                                    "https://resources.download.minecraft.net/{}/{}",
                                    &hash[0..2],
                                    hash
                                ),
                                path: format!("assets/objects/{}/{}", &hash[0..2], hash),
                                size,
                                hash: hash.to_string(),
                                ..Default::default()
                            });
                        }
                    }
                }
            }
            }
        }

        // Client jar. Modern JSONs use `downloads.client`; legacy JSONs
        // (pre-1.??) carry the jar URL directly in the top-level `url`.
        let client_entry = json
            .get("downloads")
            .and_then(|d| d.get("client"))
            .map(|client| {
                (
                    client.get("url").and_then(|u| u.as_str()).unwrap_or("").to_string(),
                    client.get("size").and_then(|s| s.as_i64()).unwrap_or(0),
                    client.get("sha1").and_then(|s| s.as_str()).unwrap_or("").to_string(),
                )
            })
            .filter(|(u, _, _)| !u.is_empty())
            .or_else(|| {
                json.get("url").and_then(|u| u.as_str()).filter(|u| !u.is_empty()).map(|u| {
                    (u.to_string(), 0, String::new())
                })
            });
        if let Some((u, size, sha1)) = client_entry {
            entries.push(DownloadEntry {
                url: u,
                path: format!("versions/{}/{}.jar", version, version),
                size,
                hash: sha1,
                ..Default::default()
            });
        }

        // Server jar: `downloads.server` in the version JSON, stored next to
        // the client jar (the official launcher's layout). Very old JSONs
        // without a `downloads` object simply have no server entry.
        if let Some(server) = json.get("downloads").and_then(|d| d.get("server")) {
            let u = server.get("url").and_then(|u| u.as_str()).unwrap_or("");
            if !u.is_empty() {
                entries.push(DownloadEntry {
                    url: u.to_string(),
                    path: format!("versions/{}/server.jar", version),
                    size: server.get("size").and_then(|s| s.as_i64()).unwrap_or(0),
                    hash: server
                        .get("sha1")
                        .and_then(|s| s.as_str())
                        .unwrap_or("")
                        .to_string(),
                    ..Default::default()
                });
            }
        }

        // Libraries (also extracts natives for already-present jars).
        let (_, lib_entries) = mc::process_libraries(&json, &self.working_dir, version, true);
        entries.extend(lib_entries);

        // Java runtime required by this version. The version JSON's
        // `javaVersion.component` names a runtime from Mojang's runtime
        // index; its files are downloaded together with the game files and
        // obey the same "Redownload all files" / SHA1 policies (see
        // src/runtime.rs and src/download.rs). Versions whose JSON (or any
        // of its `inheritsFrom` ancestors) names no runtime fall back to
        // `jre-legacy`.
        let mut runtime_warning = None;
        let component = runtime::runtime_component_for(&json);
        match runtime::build_runtime_download_entries(&component) {
            Ok(runtime_entries) => entries.extend(runtime_entries),
            Err(e) => runtime_warning = Some(e),
        }

        (entries, runtime_warning)
    }

    fn launch_download(&mut self, entries: Vec<DownloadEntry>, version: &str) {
        self.progress_version = version.to_string();
        self.show_progress = true;
        self.download_active = true;
        self.downloader_busy = true;

        let progress: Arc<Mutex<download::DownloadProgress>> = Arc::new(Mutex::new(
            download::DownloadProgress::default(),
        ));
        self.progress = progress.clone();

        // Downloads are always multithreaded (see DOWNLOAD_THREADS).
        let threads = DOWNLOAD_THREADS;
        let download_all = self.redownload_all;

        std::thread::spawn(move || {
            download::download_entries(entries, download_all, threads, progress);
        });
    }
}

fn extract_manifest_versions(json: &Value) -> Vec<ManifestVersion> {
    let mut out = Vec::new();
    if let Some(arr) = json.get("versions").and_then(|v| v.as_array()) {
        for v in arr {
            let id = v.get("id").and_then(|i| i.as_str()).unwrap_or("").to_string();
            let version_type = v.get("type").and_then(|t| t.as_str()).unwrap_or("").to_string();
            let url = v.get("url").and_then(|u| u.as_str()).unwrap_or("").to_string();
            if !id.is_empty() {
                out.push(ManifestVersion {
                    id,
                    version_type,
                    url,
                });
            }
        }
    }
    out
}

/// The system Java used when no downloaded runtime applies: `javaw.exe`
/// (resolved through PATH, so no console window appears) on Windows, `java`
/// elsewhere.
fn system_java_binary() -> String {
    if cfg!(windows) {
        "javaw.exe".to_string()
    } else {
        "java".to_string()
    }
}

// ---------------------------------------------------------------------------
// eframe App
// ---------------------------------------------------------------------------

impl eframe::App for VLauncher {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Make all text brighter: override every text color with a near-white gray so the
        // default egui gray/dim text is much more visible against the dark UI,
        // without being as blinding as pure white.
        {
            let mut visuals = egui::Visuals::dark();
            visuals.override_text_color = Some(egui::Color32::from_gray(220));
            ctx.set_visuals(visuals);
        }

        // Track the Microsoft login flow running on its worker thread.
        if self.login_active {
            self.poll_login_state(ctx);
        }

        // Keep repainting while a download is in progress.
        if self.download_active {
            let finished = self.progress.lock().map(|p| p.finished).unwrap_or(true);
            if !finished {
                ctx.request_repaint_after(Duration::from_millis(150));
            } else {
                self.download_active = false;
                self.downloader_busy = false;
                // Download finished: refresh the installed-versions list so the
                // newly downloaded version shows up in the Play combo box.
                self.versions = mc::find_installed_versions(&self.working_dir);
                if self.selected_version >= self.versions.len() {
                    self.selected_version = self.versions.len().saturating_sub(1);
                }
            }
        }

        // Footer pinned to the bottom of the window; it adapts to resizing.
        egui::TopBottomPanel::bottom("footer_panel").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label(format!("by {}", LAUNCHER_DEVELOPER));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(format!("v{}", LAUNCHER_VERSION));
                });
            });
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            self.render_main(ui);
        });

        if self.show_settings {
            self.render_settings(ctx);
        }
        if self.show_profile_manager {
            self.render_profile_manager(ctx);
        }
        if self.show_add_profile {
            self.render_add_profile(ctx);
        }
        if self.show_downloader {
            self.render_downloader(ctx);
        }
        if self.show_progress {
            self.render_progress(ctx);
        }
        if self.show_login {
            self.render_login(ctx);
        }
        if self.message.is_some() {
            self.render_message(ctx);
        }
    }
}

/// Render a row of buttons that evenly stretch to fill the full width of the
/// given UI. Each button gets an equal share of `ui.available_width()` (minus
/// the inter-button spacing), so the row always spans the whole window and
/// re-flows when the window is resized. `labels` is a list of `(label,
/// enabled)` pairs. Returns the index of the clicked button, if any.
fn full_width_button_row(ui: &mut egui::Ui, labels: &[(&str, bool)]) -> Option<usize> {
    let gap = ui.spacing().item_spacing.x;
    let count = labels.len().max(1) as f32;
    let btn_w = ((ui.available_width() - gap * (count - 1.0)) / count).max(40.0);
    let btn_h = ui.spacing().interact_size.y;
    let mut clicked = None;
    ui.horizontal(|ui| {
        for (i, (label, enabled)) in labels.iter().enumerate() {
            let btn = egui::Button::new(*label).min_size(egui::vec2(btn_w, btn_h));
            if ui.add_enabled(*enabled, btn).clicked() {
                clicked = Some(i);
            }
        }
    });
    clicked
}

impl VLauncher {
    fn render_main(&mut self, ui: &mut egui::Ui) {
        // Compute the full usable width once per frame; every widget below is
        // stretched to it so the whole UI adapts when the window is resized.
        let field_width = ui.available_width();

        // Vertical scaling: the main layout is designed for ~250 px of content
        // height (the default 350x300 window). Widget heights and gaps are
        // scaled by the available height as well, so everything grows when the
        // window gets taller and shrinks when it gets shorter.
        let available_height = ui.available_height();
        let scale = (available_height / 250.0).clamp(0.75, 3.0);
        let field_height = 26.0 * scale;
        // All action buttons (Play/Downloader/Settings/Login) share the same
        // reduced height so the account status line below the Login button
        // always fits above the footer.
        let btn_height = 24.0 * scale;
        let gap = 6.0 * scale;
        let gap_lg = 10.0 * scale;

        self.render_main_inner(ui, field_width, field_height, btn_height, gap, gap_lg, scale);
    }

    /// The actual main-window widgets (see `render_main` for the metrics).
    #[allow(clippy::too_many_arguments)]
    fn render_main_inner(
        &mut self,
        ui: &mut egui::Ui,
        field_width: f32,
        field_height: f32,
        btn_height: f32,
        gap: f32,
        gap_lg: f32,
        scale: f32,
    ) {
        ui.add_space(gap);
        // While signed in with a Microsoft account the player name is fixed
        // to the account name, so the field is disabled.
        let name_editable = self.logged_in.is_none();
        ui.add_enabled(
            name_editable,
            egui::TextEdit::singleline(&mut self.player_name)
                .desired_width(field_width)
                .min_size(egui::vec2(field_width, field_height))
                .hint_text("Player name"),
        );
        ui.add_space(gap);

        // Version combo (full width).
        let versions_empty = self.versions.is_empty();
        let selected_text = if versions_empty {
            "Versions not found".to_string()
        } else {
            self.versions
                .get(self.selected_version)
                .cloned()
                .unwrap_or_default()
        };
        egui::ComboBox::from_id_salt("version_combo")
            .selected_text(selected_text)
            .width(field_width)
            .height(field_height)
            .show_ui(ui, |ui| {
                if versions_empty {
                    ui.label("Versions not found");
                } else {
                    for (i, v) in self.versions.iter().enumerate() {
                        ui.selectable_value(&mut self.selected_version, i, v);
                    }
                }
            });
        ui.add_space(gap_lg);

        // Full-width buttons; egui centers the label inside the button.
        if ui
            .add(egui::Button::new("Play").min_size(egui::vec2(field_width, btn_height)))
            .clicked()
            && !versions_empty
        {
            let ctx = ui.ctx();
            self.do_play(ctx);
        }
        ui.add_space(gap);
        if ui
            .add(egui::Button::new("Downloader").min_size(egui::vec2(field_width, btn_height)))
            .clicked()
        {
            self.open_downloader();
        }
        ui.add_space(gap);
        if ui
            .add(egui::Button::new("Settings").min_size(egui::vec2(field_width, btn_height)))
            .clicked()
        {
            self.load_settings_from_config();
            self.show_settings = true;
        }
        ui.add_space(gap);

        // Microsoft account row: full-width Login/Logout button with the
        // account status text underneath it. The button is deliberately
        // shorter than the main action buttons.
        let logged_in = self.logged_in.is_some();
        let label = if self.login_active {
            "Cancel"
        } else if logged_in {
            "Logout"
        } else {
            "Login"
        };
        if ui
            .add(egui::Button::new(label).min_size(egui::vec2(field_width, btn_height)))
            .clicked()
        {
            if self.login_active {
                self.login_cancel.store(true, Ordering::SeqCst);
            } else if logged_in {
                self.do_logout();
            } else {
                self.start_login();
            }
        }
        ui.add_space(6.0 * scale);
        let status = if self.login_active {
            "Signing in...".to_string()
        } else if let Some(acc) = &self.logged_in {
            format!("Logged in: {}", acc.username)
        } else {
            "Not logged in (offline mode)".to_string()
        };
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::centered_and_justified(egui::Direction::LeftToRight), |ui| {
                ui.label(egui::RichText::new(status));
            });
        });
        // Extra breathing room between the status line and the bottom of
        // the window so nothing is cropped when the window is at its minimum
        // size.
        ui.add_space(gap_lg);
    }

    /// The Microsoft device-code login window.
    fn render_login(&mut self, ctx: &egui::Context) {
        let mut open = self.show_login;
        let mut cancel_clicked = false;
        let mut copy_code: Option<String> = None;
        let mut open_url: Option<String> = None;

        egui::Window::new("Microsoft login")
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .show(ctx, |ui| {
                let phase = self
                    .login_state
                    .lock()
                    .map(|s| s.phase.clone())
                    .unwrap_or(Phase::Requesting);

                // Renders the device code + verification URL block.
                let mut render_code = |ui: &mut egui::Ui, user_code: &str, verification_uri: &str| {
                    ui.label("Sign in with your Microsoft account:");
                    ui.add_space(4.0);
                    ui.label(format!("1. Open {} in your browser", verification_uri));
                    ui.label("2. Enter this code:");
                    ui.add_space(2.0);
                    ui.horizontal(|ui| {
                        ui.add(egui::Label::new(
                            egui::RichText::new(user_code)
                                .monospace()
                                .strong()
                                .size(18.0),
                        ));
                        if ui.button("Copy").clicked() {
                            copy_code = Some(user_code.to_string());
                        }
                    });
                    ui.add_space(4.0);
                    ui.label(format!("Or visit http://microsoft.com/link?otc={}", user_code));
                    ui.add_space(4.0);
                    if ui.button("Open in browser").clicked() {
                        open_url = Some(verification_uri.to_string());
                    }
                };

                match &phase {
                    Phase::Requesting => {
                        ui.spinner();
                        ui.label("Requesting a device code from Microsoft...");
                    }
                    Phase::WaitingForCode { user_code, verification_uri } => {
                        render_code(ui, user_code, verification_uri);
                    }
                    Phase::Polling { user_code, verification_uri } => {
                        // Keep showing the code while we poll, in case the
                        // user missed it or closed the browser tab.
                        ui.spinner();
                        ui.label("Waiting for you to finish signing in...");
                        ui.add_space(6.0);
                        render_code(ui, user_code, verification_uri);
                    }
                    Phase::ObtainingXbox => {
                        ui.spinner();
                        ui.label("Obtaining Xbox Live tokens...");
                    }
                    Phase::ObtainingMinecraft => {
                        ui.spinner();
                        ui.label("Obtaining your Minecraft token...");
                    }
                    _ => {}
                }

                ui.add_space(8.0);
                if ui.button("Cancel").clicked() {
                    cancel_clicked = true;
                }
            });

        if let Some(code) = copy_code {
            ctx.copy_text(code);
        }
        if let Some(url) = open_url {
            std::thread::spawn(move || utils::open_url(&url));
        }

        if cancel_clicked {
            self.login_cancel.store(true, Ordering::SeqCst);
        }

        // Closing the window with the X cancels the login as well.
        if !open && self.login_active {
            self.login_cancel.store(true, Ordering::SeqCst);
        }
        self.show_login = open;
    }

    fn render_settings(&mut self, ctx: &egui::Context) {
        let mut open = self.show_settings;
        let mut save_clicked = false;
        let mut browse_java = false;
        egui::Window::new("Vortex Launcher Settings")
            .open(&mut open)
            .resizable(true)
            .collapsible(false)
            .default_width(SETTINGS_WIDTH)
            .show(ctx, |ui| {
                // Widgets stretch to the window's current width, so resizing
                // the window re-lays-out everything.
                let field_width = ui.available_width();
                let item_gap = ui.spacing().item_spacing.x;
                // Subtract the Browse button, the row gap AND the text field's
                // own 8px horizontal margin so the row fills exactly.
                let java_field_width =
                    (field_width - BROWSE_BUTTON_WIDTH - item_gap - TEXT_EDIT_MARGIN_X).max(120.0);

                ui.add(egui::Label::new("Launch parameters:"));
                ui.add_enabled(
                    self.use_custom_params,
                    egui::TextEdit::singleline(&mut self.launch_args).desired_width(field_width),
                );
                ui.add_space(4.0);

                ui.add(egui::Label::new("Path to Java binary:"));
                // Row: text field + "Browse" button opening a native file picker.
                ui.horizontal(|ui| {
                    ui.add_enabled(
                        self.use_custom_java,
                        egui::TextEdit::singleline(&mut self.java_path)
                            .desired_width(java_field_width),
                    );
                    if ui
                        .add_sized(
                            [BROWSE_BUTTON_WIDTH, ui.spacing().interact_size.y],
                            egui::Button::new("Browse"),
                        )
                        .clicked()
                    {
                        browse_java = true;
                    }
                });
                ui.add_space(4.0);

                ui.add(egui::Label::new("RAM (MB):"));
                ui.add(
                    egui::TextEdit::singleline(&mut self.ram_amount).desired_width(field_width),
                );
                ui.add_space(4.0);

                ui.checkbox(&mut self.download_missing_libs, "Download missing libraries on game start");
                ui.checkbox(&mut self.save_launch_string, "Save the launch string to a file");
                ui.checkbox(&mut self.use_custom_java, "Use custom Java");
                ui.checkbox(&mut self.use_custom_params, "Use custom launch parameters");
                ui.checkbox(&mut self.keep_launcher_open, "Keep the launcher open");
                ui.add_space(6.0);

                // "Profiles" and "Save and apply" share the full window width
                // equally and stretch to fill it.
                if let Some(i) = full_width_button_row(
                    ui,
                    &[("Profiles", true), ("Save and apply", true)],
                ) {
                    if i == 0 {
                        self.show_profile_manager = true;
                    } else {
                        self.save_settings_to_config();
                        save_clicked = true;
                    }
                }
            });
        // Native file picker for the Java binary. The OS dialog runs on this
        // thread and is modal, so the UI simply pauses until it is dismissed.
        if browse_java {
            let mut dialog = rfd::FileDialog::new().set_title("Select the Java binary");
            if cfg!(windows) {
                dialog = dialog.add_filter("Java executable", &["exe"]);
            }
            if let Some(path) = dialog.pick_file() {
                self.java_path = path.display().to_string();
                // Picking a binary implies the user wants to use it.
                self.use_custom_java = true;
            }
        }

        // Same overwrite bug as the progress window: a programmatic close
        // inside the closure was clobbered by `self.show_settings = open`.
        self.show_settings = open && !save_clicked;
    }

    /// The "Profile manager" window: a list of profiles (name + game path)
    /// with Select / Add / Remove buttons. Index 0 of the displayed list is
    /// the built-in "Default" profile (the launcher's own directory); it can
    /// be selected but not removed.
    fn render_profile_manager(&mut self, ctx: &egui::Context) {
        let mut open = self.show_profile_manager;
        let mut select_clicked = false;
        let mut add_clicked = false;
        let mut remove_clicked = false;

        // Displayed entries: Default first, then the stored profiles.
        let mut entries: Vec<(String, String)> = vec![(
            "Default".to_string(),
            launcher_working_dir().display().to_string(),
        )];
        for p in &self.profiles.profiles {
            entries.push((p.name.clone(), p.path.display().to_string()));
        }
        if self.profile_manager_selected >= entries.len() {
            self.profile_manager_selected = entries.len() - 1;
        }
        let sel = self.profile_manager_selected;
        let active_name = self.profiles.selected_profile().map(|p| p.name.clone());

        egui::Window::new("Profile manager")
            .open(&mut open)
            .resizable(true)
            .collapsible(false)
            .default_size([PROFILE_MANAGER_WIDTH, PROFILE_MANAGER_HEIGHT])
            .show(ctx, |ui| {
                // Reserve the exact height of the button row (plus the spacing
                // egui inserts around it) so the scrollable list fills precisely
                // the remaining space. This keeps the window from auto-growing
                // every frame while still adapting when it is resized.
                let spacing_y = ui.spacing().item_spacing.y;
                let btn_h = ui.spacing().interact_size.y;
                let gap = 6.0;
                let reserved = gap + btn_h + 2.0 * spacing_y;
                let list_height = (ui.available_height() - reserved).max(60.0);

                egui::ScrollArea::vertical()
                    .max_height(list_height)
                    .show(ui, |ui| {
                        for (i, (name, path)) in entries.iter().enumerate() {
                            let active = if i == 0 {
                                active_name.is_none()
                            } else {
                                active_name.as_deref() == Some(name.as_str())
                            };
                            let suffix = if active { "  (active)" } else { "" };
                            let resp = ui.selectable_label(
                                i == sel,
                                egui::RichText::new(format!("{}: {}{}", name, path, suffix)),
                            );
                            let clicked = resp.clicked();
                            resp.on_hover_text(format!("{}: {}", name, path));
                            if clicked {
                                self.profile_manager_selected = i;
                            }
                        }
                    });
                ui.add_space(gap);
                match full_width_button_row(
                    ui,
                    &[("Select", true), ("Add", true), ("Remove", sel > 0)],
                ) {
                    Some(0) => select_clicked = true,
                    Some(1) => add_clicked = true,
                    Some(2) => remove_clicked = true,
                    _ => {}
                }
            });

        if select_clicked {
            if sel == 0 {
                self.switch_profile(None);
            } else if let Some(p) = self.profiles.profiles.get(sel - 1) {
                let p = p.clone();
                self.switch_profile(Some(&p));
            }
        }
        if add_clicked {
            self.show_add_profile = true;
        }
        if remove_clicked && sel > 0 {
            let removed_was_selected = self
                .profiles
                .selected_profile()
                .map(|p| p.name == self.profiles.profiles[sel - 1].name)
                .unwrap_or(false);
            self.profiles.remove(sel - 1);
            if removed_was_selected {
                // The launcher is no longer pointing at a stored profile:
                // fall back to the Default one immediately.
                self.switch_profile(None);
            } else {
                // The removed row shifts the list; keep the highlight on the
                // profile that took its place.
                self.profile_manager_selected = sel - 1;
            }
        }

        self.show_profile_manager = open;
    }

    /// The "Add profile" window: two editable text fields (profile name and
    /// game path) plus a folder picker, opened by the profile manager's Add
    /// button. Profiles with whitespace in their names/paths are supported.
    fn render_add_profile(&mut self, ctx: &egui::Context) {
        let mut open = self.show_add_profile;
        let mut add_clicked = false;
        let mut cancel_clicked = false;
        let mut browse_clicked = false;

        egui::Window::new("Add profile")
            .open(&mut open)
            .resizable(true)
            .collapsible(false)
            .default_width(PROFILE_MANAGER_WIDTH)
            .show(ctx, |ui| {
                // Widgets stretch to the window's current width.
                let field_width = ui.available_width();
                let item_gap = ui.spacing().item_spacing.x;
                // Subtract the Browse button, the row gap AND the text field's
                // own 8px horizontal margin so the row fills exactly.
                let path_field_width =
                    (field_width - BROWSE_BUTTON_WIDTH - item_gap - TEXT_EDIT_MARGIN_X).max(120.0);

                ui.add(egui::Label::new("Profile name:"));
                ui.add(
                    egui::TextEdit::singleline(&mut self.new_profile_name)
                        .desired_width(field_width),
                );
                ui.add_space(4.0);

                ui.add(egui::Label::new("Game path:"));
                // Row: text field + "Browse" button opening a native folder picker.
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.new_profile_path)
                            .desired_width(path_field_width),
                    );
                    if ui
                        .add_sized(
                            [BROWSE_BUTTON_WIDTH, ui.spacing().interact_size.y],
                            egui::Button::new("Browse"),
                        )
                        .clicked()
                    {
                        browse_clicked = true;
                    }
                });
                ui.add_space(6.0);

                if let Some(i) = full_width_button_row(ui, &[("Add", true), ("Cancel", true)]) {
                    if i == 0 {
                        add_clicked = true;
                    } else {
                        cancel_clicked = true;
                    }
                }
            });

        // Native folder picker for the game directory. The OS dialog runs on
        // this thread and is modal, so the UI simply pauses until dismissed.
        if browse_clicked {
            if let Some(dir) = rfd::FileDialog::new()
                .set_title("Select the game (working) directory")
                .pick_folder()
            {
                self.new_profile_path = dir.display().to_string();
            }
        }

        if add_clicked {
            let name = self.new_profile_name.trim().to_string();
            let path = self.new_profile_path.trim().to_string();
            if name.is_empty() {
                self.message =
                    Some(("Add profile".to_string(), "Enter a profile name.".to_string()));
            } else if path.is_empty() {
                self.message =
                    Some(("Add profile".to_string(), "Enter a game path.".to_string()));
            } else {
                // Relative paths are resolved against the launcher directory
                // so they stay stable across working-directory switches.
                let path_buf = {
                    let p = Path::new(&path);
                    if p.is_absolute() {
                        p.to_path_buf()
                    } else {
                        launcher_working_dir().join(p)
                    }
                };
                match self.profiles.add(name, path_buf) {
                    Ok(()) => {
                        self.new_profile_name.clear();
                        self.new_profile_path.clear();
                        // Highlight the newly added profile in the list.
                        self.profile_manager_selected = self.profiles.profiles.len();
                        self.message = Some((
                            "Add profile".to_string(),
                            "Profile added.".to_string(),
                        ));
                        open = false;
                    }
                    Err(e) => self.message = Some(("Add profile".to_string(), e)),
                }
            }
        }

        if cancel_clicked {
            open = false;
        }
        self.show_add_profile = open;
    }

    fn render_downloader(&mut self, ctx: &egui::Context) {
        let mut open = self.show_downloader;
        egui::Window::new("Client Downloader")
            .open(&mut open)
            .resizable(true)
            .collapsible(false)
            .show(ctx, |ui| {
                // Stretch the widgets to the current window width so they
                // scale when the window is resized.
                let width = ui.available_width();

                let list = self.filtered_manifest_versions();
                if list.is_empty() {
                    ui.label("No versions available");
                } else {
                    let idx = self.selected_manifest_version.min(list.len() - 1);
                    let mut new_idx = idx;
                    egui::ComboBox::from_id_salt("manifest_combo")
                        .selected_text(list[idx].id.clone())
                        .width(width)
                        .show_ui(ui, |ui| {
                            for (i, v) in list.iter().enumerate() {
                                ui.selectable_value(&mut new_idx, i, &v.id);
                            }
                        });
                    self.selected_manifest_version = new_idx;
                }
                ui.add_space(4.0);
                ui.checkbox(&mut self.show_all_versions, "Show all versions");
                ui.checkbox(&mut self.redownload_all, "Redownload all files");
                ui.add_space(6.0);

                if ui
                    .add_enabled(
                        !self.downloader_busy && !self.download_active,
                        egui::Button::new("Download").min_size(egui::vec2(width, 30.0)),
                    )
                    .clicked()
                {
                    self.start_download();
                }
            });
        // Persist the downloader preferences when the window is closed
        // (mirrors the original's on-close WritePreferenceInteger calls).
        if !open && self.show_downloader {
            self.config.set_int("ShowAllVersions", self.show_all_versions as i32);
            self.config.set_int("RedownloadFiles", self.redownload_all as i32);
            self.config.save();
        }
        self.show_downloader = open;
    }

    fn render_progress(&mut self, ctx: &egui::Context) {
        let mut open = self.show_progress;
        let mut ok_clicked = false;
        let (total, done, _failed, finished, message) = {
            let p = self.progress.lock().unwrap_or_else(|e| e.into_inner());
            (p.total, p.done, p.failed, p.finished, p.message.clone())
        };

        egui::Window::new("Download progress")
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .show(ctx, |ui| {
                ui.label(format!("Version: {}", self.progress_version));
                ui.label(if message.is_empty() {
                    format!("Files remaining: {}", total.saturating_sub(done))
                } else {
                    message.clone()
                });

                let fraction = if total == 0 {
                    0.0
                } else {
                    done as f32 / total as f32
                };
                ui.add(egui::ProgressBar::new(fraction).desired_height(20.0));

                if finished && ui.button("OK").clicked() {
                    ok_clicked = true;
                }
            });

        // Close via the OK button OR the window's X (open == false). The
        // previous code set self.show_progress inside the closure but then
        // unconditionally overwrote it with `open`, so the OK click never
        // took effect. Versions are refreshed in update() when the download
        // finishes, so here we only need to dismiss the window.
        self.show_progress = open && !ok_clicked;
    }

    fn render_message(&mut self, ctx: &egui::Context) {
        let (title, body) = self.message.clone().unwrap();
        let mut close = false;
        egui::Window::new(title)
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.label(body);
                ui.add_space(6.0);
                if ui.button("OK").clicked() {
                    close = true;
                }
            });
        if close {
            self.message = None;
        }
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Quote a single argument for the saved launch string so that arguments
/// containing spaces survive re-parsing by the platform's shell.
///
/// The escaping rules differ between platforms, so this dispatches to
/// [`quote_posix`] (sh/bash) or [`quote_windows`] (cmd.exe / PowerShell).
fn shell_quote_arg(arg: &str) -> String {
    if cfg!(windows) {
        quote_windows(arg)
    } else {
        quote_posix(arg)
    }
}

/// POSIX shell quoting: wrap in double quotes and escape the characters a shell
/// interprets inside them.
fn quote_posix(arg: &str) -> String {
    // Arguments made only of "safe" characters need no quoting at all.
    let safe = !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:=@+".contains(c));
    if safe {
        return arg.to_string();
    }

    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    for c in arg.chars() {
        if matches!(c, '"' | '\\' | '$' | '`') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// Windows quoting (cmd.exe + the CommandLineToArgvW rules used by the CRT and
/// by Java).
///
/// Backslashes are NOT escape characters on Windows, so paths such as
/// `C:\Users\me\game` must be written verbatim — escaping them (as a POSIX
/// shell needs) turns every separator into `\\` and breaks the command. A `"`
/// is escaped as `\"`, and a run of backslashes immediately before a quote (or
/// before the closing quote) is doubled so it cannot escape that quote.
fn quote_windows(arg: &str) -> String {
    // Only quote when the argument would otherwise be split or swallowed.
    let needs_quote = arg.is_empty()
        || arg
            .chars()
            .any(|c| c.is_whitespace() || c == '"' || c == '%' || c == '^' || c == '&');
    if !needs_quote {
        return arg.to_string();
    }

    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                // A run of N backslashes followed by a quote parses as N
                // backslashes plus a *delimiter*, so to keep the quote as
                // literal content the run must be written with 2N+1
                // backslashes (2N+1 + quote => N backslashes + a literal
                // quote).
                for _ in 0..(backslashes * 2 + 1) {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            _ => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(c);
            }
        }
    }
    // A trailing backslash run would escape the closing quote: double it too.
    for _ in 0..backslashes * 2 {
        out.push('\\');
    }
    out.push('"');
    out
}

fn print_help(profile: Option<&profiles::Profile>) {
    // Show the active profile line only when a non-default profile is in use.
    let profile_line = match profile {
        Some(p) => format!(
            "Using profile: \"{}\" (game path: {})\n",
            p.name,
            p.path.display()
        ),
        None => String::new(),
    };
    println!(
        "Vortex Minecraft Launcher NG v{}\n{}Usage: vlauncher [OPTIONS]\n\
\
Options:\n\
  --version <id>       Run the specified installed version (launches the game)\n\
  --versions           Show all downloaded versions\n\
  --username <name>    Set the player name (overwritten by the Microsoft account\n\
                       name when logged in)\n\
  --ram <MB>           Set the amount of RAM in megabytes\n\
  --download-list      Show versions available for download (releases only)\n\
  --download-list-all  Show all versions available for download\n\
  --download <id>      Download the specified version, printing progress\n\
  --redownload         With --download: force re-downloading all files\n\
  --help, -h           Show this help and exit\n\
\
With no options the launcher opens its graphical window.",
        LAUNCHER_VERSION, profile_line
    );
}

/// `--download-list` / `--download-list-all`: fetch the version manifest and
/// print the available versions (releases only, or everything).
fn run_cli_download_list(show_all: bool) -> eframe::Result {
    let text = match download::http_get(VERSION_MANIFEST_URL) {
        Some(t) => t,
        None => {
            eprintln!("Seems like you have no internet connection.");
            std::process::exit(1);
        }
    };
    let json: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => {
            eprintln!("Failed to parse version manifest.");
            std::process::exit(1);
        }
    };

    let versions = extract_manifest_versions(&json);
    let mut count = 0;
    // The manifest lists the newest versions first; print them in reverse so
    // the most recent versions appear at the bottom of the CLI list.
    for v in versions.iter().rev() {
        if !show_all && v.version_type != "release" {
            continue;
        }
        println!("{:<28} {}", v.id, v.version_type);
        count += 1;
    }
    if count == 0 {
        println!("No versions available.");
    }
    Ok(())
}

/// `--download <id>`: download the given version (version json + libraries +
/// assets + client jar), printing progress to the terminal. `--redownload`
/// forces re-downloading every file.
fn run_cli_download(args: &[String], pos: usize, redownload: bool) -> eframe::Result {
    let version = match args.get(pos + 1) {
        Some(v) => v.clone(),
        None => {
            eprintln!("--download requires a version id.");
            std::process::exit(1);
        }
    };

    let text = match download::http_get(VERSION_MANIFEST_URL) {
        Some(t) => t,
        None => {
            eprintln!("Seems like you have no internet connection.");
            std::process::exit(1);
        }
    };
    let json: Value = serde_json::from_str(&text).unwrap_or_default();
    let versions = extract_manifest_versions(&json);
    let url = match versions.iter().find(|v| v.id == version) {
        Some(v) => v.url.clone(),
        None => {
            eprintln!("Version '{}' was not found in the version manifest.", version);
            std::process::exit(1);
        }
    };

    let app = VLauncher::new();

    // Download the version JSON first (mirrors the GUI downloader).
    let _ = std::fs::create_dir_all(app.working_dir.join("versions").join(&version));
    let json_path = app
        .working_dir
        .join("versions")
        .join(&version)
        .join(format!("{}.json", version));
    let version_json = match download::http_get(&url) {
        Some(t) => t,
        None => {
            eprintln!("Failed to download the version JSON for '{}'.", version);
            std::process::exit(1);
        }
    };
    let _ = std::fs::write(&json_path, &version_json);

    let (entries, runtime_warning) = app.build_download_list(&version, &version_json);
    if let Some(w) = runtime_warning {
        println!("Warning: {}", w.replace('\n', " "));
    }
    if entries.is_empty() {
        println!("Nothing to download for '{}'.", version);
        return Ok(());
    }

    println!("Downloading {} ({} files)...", version, entries.len());

    let progress: download::ProgressArc = Arc::new(Mutex::new(download::DownloadProgress::default()));
    let worker_progress = progress.clone();
    std::thread::spawn(move || {
        download::download_entries(entries, redownload, DOWNLOAD_THREADS, worker_progress);
    });

    // Print progress to the terminal until the download finishes.
    let mut last_done = 0usize;
    loop {
        let (done, total, failed, finished, message) = {
            let p = progress.lock().unwrap_or_else(|e| e.into_inner());
            (p.done, p.total, p.failed, p.finished, p.message.clone())
        };
        if total > 0 && (done != last_done || finished) {
            last_done = done;
            let percent = (done * 100).checked_div(total).unwrap_or(100);
            print!(
                "\rDownloading {}: {}/{} files ({}%)   ",
                version,
                done,
                total,
                percent
            );
            use std::io::Write;
            let _ = std::io::stdout().flush();
        }
        if finished {
            println!();
            println!("{}", message);
            if failed > 0 {
                std::process::exit(1);
            }
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Headless launch used when `--version` is passed on the command line.
fn run_cli_launch(args: &[String], version_pos: usize) -> eframe::Result {
    let mut app = VLauncher::new();

    // --ram <MB>
    if let Some(pos) = args.iter().position(|a| a == "--ram") {
        match args.get(pos + 1) {
            Some(v) => app.ram_amount = v.trim().to_string(),
            None => {
                eprintln!("--ram requires a value (amount of RAM in MB).");
                std::process::exit(1);
            }
        }
    }

    // --username <name>
    if let Some(pos) = args.iter().position(|a| a == "--username") {
        match args.get(pos + 1) {
            Some(v) => app.player_name = v.trim().to_string(),
            None => {
                eprintln!("--username requires a value.");
                std::process::exit(1);
            }
        }
    }

    // The logged-in Microsoft account name overwrites the username, exactly
    // like the GUI (the name field is disabled while signed in).
    if let Some(acc) = app.logged_in.clone() {
        if !acc.username.is_empty() {
            app.player_name = acc.username;
        }
    }

    // --version <id>: the version to run.
    let version = match args.get(version_pos + 1) {
        Some(v) => v.clone(),
        None => {
            eprintln!("--version requires a version id.");
            std::process::exit(1);
        }
    };
    match app.versions.iter().position(|v| v == &version) {
        Some(i) => app.selected_version = i,
        None => {
            eprintln!("Version '{}' is not installed.", version);
            if app.versions.is_empty() {
                eprintln!("No versions are installed.");
            } else {
                eprintln!("Installed versions: {}", app.versions.join(", "));
            }
            std::process::exit(1);
        }
    }

    match app.play() {
        Ok(warning) => {
            if let Some(w) = warning {
                println!("Warning: {}", w.replace('\n', " "));
            }
            println!(
                "Launching {} as {}...",
                version, app.player_name
            );
        }
        Err(msg) => {
            eprintln!("{}", msg);
            std::process::exit(1);
        }
    }

    Ok(())
}

fn main() -> eframe::Result {
    let args: Vec<String> = std::env::args().skip(1).collect();

    if args.iter().any(|a| a == "--help" || a == "-h") {
        let launcher_dir = launcher_working_dir();
        let store = profiles::ProfilesStore::load(&launcher_dir);
        print_help(store.selected_profile());
        return Ok(());
    }

    if args.iter().any(|a| a == "--versions") {
        let launcher_dir = launcher_working_dir();
        let store = profiles::ProfilesStore::load(&launcher_dir);
        let versions = mc::find_installed_versions(&store.selected_dir(&launcher_dir));
        if versions.is_empty() {
            println!("No versions installed.");
        } else {
            for v in &versions {
                println!("{}", v);
            }
        }
        return Ok(());
    }

    if args.iter().any(|a| a == "--download-list" || a == "--download-list-all") {
        return run_cli_download_list(args.iter().any(|a| a == "--download-list-all"));
    }

    if let Some(pos) = args.iter().position(|a| a == "--download") {
        let redownload = args.iter().any(|a| a == "--redownload");
        return run_cli_download(&args, pos, redownload);
    }

    // Any --version option launches the game headlessly.
    if let Some(pos) = args.iter().position(|a| a == "--version") {
        return run_cli_launch(&args, pos);
    }

    // Any remaining option-looking argument is a typo: fail loudly instead
    // of silently opening the GUI (values for the options above do not
    // start with '-', and they were handled by earlier branches).
    if args.iter().any(|a| a.starts_with('-')) {
        eprintln!("Unknown option. Run with --help for usage.");
        std::process::exit(2);
    }

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT])
            .with_min_inner_size([MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT])
            .with_resizable(true),
        ..Default::default()
    };

    eframe::run_native(
        "Vortex Minecraft Launcher NG",
        native_options,
        Box::new(|_cc| Ok(Box::new(VLauncher::new()))),
    )
}
#[cfg(test)]
mod tests {
    use super::{quote_posix, quote_windows, shell_quote_arg};

    #[test]
    fn test_shell_quote_arg() {
        if cfg!(windows) {
            assert_eq!(shell_quote_arg("-Xmx2500M"), "-Xmx2500M");
            assert_eq!(shell_quote_arg("-Dfoo=bar baz"), "\"-Dfoo=bar baz\"");
        } else {
            assert_eq!(shell_quote_arg("-Xmx2500M"), "-Xmx2500M");
            assert_eq!(shell_quote_arg("-Dfoo=bar baz"), "\"-Dfoo=bar baz\"");
            assert_eq!(shell_quote_arg("a\"b"), "\"a\\\"b\"");
            assert_eq!(shell_quote_arg(""), "\"\"");
            // Quoted args re-parse to the original under a POSIX shell.
            assert_eq!(shell_quote_arg("-Dmc=hello world"), "\"-Dmc=hello world\"");
        }
    }

    #[test]
    fn test_quote_posix() {
        assert_eq!(quote_posix("-Xmx2500M"), "-Xmx2500M");
        assert_eq!(quote_posix("-Dfoo=bar baz"), "\"-Dfoo=bar baz\"");
        assert_eq!(quote_posix("--tweakClass a.b.C"), "\"--tweakClass a.b.C\"");
        assert_eq!(quote_posix("a\"b"), "\"a\\\"b\"");
        assert_eq!(quote_posix(""), "\"\"");
        // Backslashes and `$` are escape characters inside POSIX double quotes.
        assert_eq!(quote_posix("a\\b"), "\"a\\\\b\"");
        assert_eq!(quote_posix("a $b"), "\"a \\$b\"");
    }

    #[test]
    fn test_quote_windows_paths_keep_single_backslashes() {
        // The regression: Windows paths must not get their separators doubled.
        assert_eq!(
            quote_windows(r#"-Djava.library.path=C:\Users\me\natives"#),
            r#"-Djava.library.path=C:\Users\me\natives"#
        );
        // Contains a space, so it IS quoted - but the backslashes stay single.
        assert_eq!(
            quote_windows(r#"-cp C:\Users\me\dust\versions\1.20\1.20.jar"#),
            r#""-cp C:\Users\me\dust\versions\1.20\1.20.jar""#
        );
        assert_eq!(
            quote_windows(r#"C:\Program Files\Java\jdk-21\bin\java.exe"#),
            r#""C:\Program Files\Java\jdk-21\bin\java.exe""#
        );
        // Embedded quote: the backslash run before it is doubled, quote escaped.
        assert_eq!(quote_windows("a\\\"b"), r#""a\\\"b""#);
        // Backslashes not followed by a quote are verbatim (no doubling).
        assert_eq!(quote_windows("C:\\dir\\ x"), r#""C:\dir\ x""#);
        // A backslash run right before the closing quote is doubled, so the
        // parser does not treat it as escaping the quote.
        assert_eq!(quote_windows("a b\\"), r##""a b\\""##);
        assert_eq!(quote_windows(""), "\"\"");
        assert_eq!(quote_windows("-Xmx2500M"), "-Xmx2500M");
    }

    /// Applies the documented CommandLineToArgvW backslash rules to the inside
    /// of a quoted argument, so quoting can be round-tripped in tests.
    fn unquote_windows(quoted: &str) -> String {
        assert!(
            quoted.len() >= 2 && quoted.starts_with('"') && quoted.ends_with('"'),
            "not quoted: {quoted:?}"
        );
        let inner = &quoted[1..quoted.len() - 1];
        let mut out = String::new();
        let mut backslashes = 0usize;
        for c in inner.chars() {
            match c {
                // Inside a quoted region backslashes are literal unless they
                // precede a quote.
                '\\' => backslashes += 1,
                '"' => {
                    for _ in 0..backslashes / 2 {
                        out.push('\\');
                    }
                    if backslashes % 2 == 1 {
                        out.push('"');
                    }
                    backslashes = 0;
                }
                _ => {
                    for _ in 0..backslashes {
                        out.push('\\');
                    }
                    backslashes = 0;
                    out.push(c);
                }
            }
        }
        // A trailing run before the closing quote: 2N backslashes parse as N.
        for _ in 0..backslashes / 2 {
            out.push('\\');
        }
        out
    }

    #[test]
    fn test_quote_windows_round_trip() {
        for arg in [
            r#"C:\Users\me\Desktop\dust"#,
            r#"C:\Program Files\Java\bin\java.exe"#,
            r#"-Dfoo=bar baz"#,
            r#"a\"b"#,
            r#"a b\"#,
            r#"C:\dir\\ "#,
        ] {
            let quoted = quote_windows(arg);
            let round_tripped = if quoted.len() >= 2 && quoted.starts_with('"') && quoted.ends_with('"')
            {
                unquote_windows(&quoted)
            } else {
                quoted.clone()
            };
            assert_eq!(round_tripped, arg, "round-trip failed for {arg:?}");
        }
    }
}
