// Microsoft account (MSA / Xbox Live) authentication for Minecraft Java
// Edition — a Rust port of the relevant parts of prismarine-auth.
//
// Flow (mirrors prismarine-auth's device-code "live" flow):
//
//   1. MSA: request a device code from login.live.com, show it to the user,
//      then poll for an access token + refresh token. Both are cached to
//      disk; on later runs the access token is refreshed silently using the
//      refresh token, so the user does not have to sign in every time.
//   2. Xbox Live: exchange the MSA token for user/device/title tokens and an
//      XSTS token. Every request is signed with an ephemeral ECDSA P-256 key
//      using Microsoft's "policy 1" scheme (same as prismarine-auth).
//   3. Minecraft: exchange the XSTS token at api.minecraftservices.com for
//      the Minecraft Java Edition access token used when launching the game.
//
// All tokens are cached in a single JSON file (`auth/cache.json` next to the
// launcher executable), mirroring prismarine-auth's FileCache layout.

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use p256::ecdsa::{signature::hazmat::PrehashSigner as _, SigningKey};
use p256::elliptic_curve::Generate as _;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

// The Microsoft client ID used by prismarine-auth by default for Minecraft
// Java device-code logins (the "Minecraft: Nintendo Switch Edition" title,
// whose client ID works with the `live` flow).
const MSA_CLIENT_ID: &str = "00000000441cc96b";
const MSA_SCOPES: &str = "service::user.auth.xboxlive.com::MBI_SSL";

const LIVE_DEVICE_CODE_URL: &str = "https://login.live.com/oauth20_connect.srf";
const LIVE_TOKEN_URL: &str = "https://login.live.com/oauth20_token.srf";

const XBL_USER_AUTH: &str = "https://user.auth.xboxlive.com/user/authenticate";
const XBL_DEVICE_AUTH: &str = "https://device.auth.xboxlive.com/device/authenticate";
const XBL_TITLE_AUTH: &str = "https://title.auth.xboxlive.com/title/authenticate";
const XBL_XSTS_AUTH: &str = "https://xsts.auth.xboxlive.com/xsts/authorize";

const MC_LOGIN_WITH_XBOX: &str = "https://api.minecraftservices.com/authentication/login_with_xbox";
const MC_PROFILE_URL: &str = "https://api.minecraftservices.com/minecraft/profile";

/// The XSTS relying party used for Minecraft Java Edition.
pub const MC_JAVA_XSTS_RELYING_PARTY: &str = "rp://api.minecraftservices.com/";

const HTTP_AGENT: &str = "MinecraftLauncher/2.2.10675";

/// Xbox Live error codes (copied from prismarine-auth's Constants.js).
fn xbox_error_message(code: i64) -> Option<&'static str> {
    match code {
        2148916227 => Some("Your account was banned by Xbox for violating one or more Community Standards for Xbox and is unable to be used."),
        2148916229 => Some("Your account is currently restricted and your guardian has not given you permission to play online. Login to https://account.microsoft.com/family/ and have your guardian change your permissions."),
        2148916233 => Some("Your account currently does not have an Xbox profile. Please create one at https://signup.live.com/signup"),
        2148916234 => Some("Your account has not accepted Xbox's Terms of Service. Please login and accept them."),
        2148916235 => Some("Your account resides in a region that Xbox has not authorized use from. Xbox has blocked your attempt at logging in."),
        2148916236 => Some("Your account requires proof of age. Please login to https://login.live.com/login.srf and provide proof of age."),
        2148916237 => Some("Your account has reached its limit for playtime. Your account has been blocked from logging in."),
        2148916238 => Some("The account date of birth is under 18 years and cannot proceed unless the account is added to a family by an adult."),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// The cached account data used when launching the game.
#[derive(Clone, Debug)]
pub struct Account {
    pub username: String,
    /// The Minecraft profile UUID (32 hex chars, no dashes).
    pub uuid: String,
    /// The Minecraft Java Edition access token.
    pub access_token: String,
    /// The Xbox user XUID (may be empty).
    pub xuid: String,
}

/// Progress of a running login, polled by the GUI.
#[derive(Clone, Debug)]
pub enum Phase {
    /// Requesting a device code from Microsoft.
    Requesting,
    /// Device code issued; waiting for the user to sign in at the URL.
    WaitingForCode { user_code: String, verification_uri: String },
    /// Polling Microsoft for the token after the code was issued. The code
    /// is kept here as well so the user can always see it while waiting.
    Polling { user_code: String, verification_uri: String },
    /// Exchanging tokens through Xbox Live (user/device/title/XSTS).
    ObtainingXbox,
    /// Exchanging the XSTS token for a Minecraft Java token.
    ObtainingMinecraft,
    /// Login finished successfully; `account` holds the result.
    Done,
    /// The user cancelled the login.
    Cancelled,
    /// Login failed; `error` holds the message.
    Failed,
}

#[derive(Clone)]
pub struct LoginState {
    pub phase: Phase,
    pub account: Option<Account>,
    pub error: Option<String>,
}

impl Default for LoginState {
    fn default() -> Self {
        LoginState {
            phase: Phase::Requesting,
            account: None,
            error: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Time helpers
// ---------------------------------------------------------------------------

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Windows filetime in 100ns ticks since 1601, used by the policy-1 signing.
fn windows_timestamp() -> u64 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    (secs + 11_644_473_600).saturating_mul(10_000_000)
}

/// Days since the Unix epoch (Howard Hinnant's `days_from_civil`).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Parse an ISO-8601 UTC timestamp like `2026-01-02T03:04:05Z` (an optional
/// fractional part is accepted) into milliseconds since the Unix epoch.
fn iso_to_epoch_ms(s: &str) -> Option<i64> {
    let s = s.trim();
    let s = s.strip_suffix('Z').unwrap_or(s);
    let (date, time) = s.split_once(['T', ' '])?;
    let mut di = date.split('-');
    let y: i64 = di.next()?.parse().ok()?;
    let m: i64 = di.next()?.parse().ok()?;
    let d: i64 = di.next()?.parse().ok()?;
    // An offset such as `+05:00` may be appended to the seconds (or to the
    // fractional part); it is not part of the time value. Strip it first so
    // the fractional-second split below sees only digits.
    let (time, offset_min) = match time.split_once(['+', '-']) {
        Some((head, off)) => {
            let sign: i64 = if time.contains('+') { 1 } else { -1 };
            let mut oi = off.split(':');
            let oh: i64 = oi.next().and_then(|v| v.parse().ok()).unwrap_or(0);
            let om: i64 = oi.next().and_then(|v| v.parse().ok()).unwrap_or(0);
            (head, sign * (oh.abs() * 60 + om.abs()))
        }
        None => (time, 0),
    };
    let (time, frac) = match time.split_once('.') {
        Some((a, b)) => (a, b),
        None => (time, ""),
    };
    let mut ti = time.split(':');
    let h: i64 = ti.next()?.parse().ok()?;
    let mi: i64 = ti.next()?.parse().ok()?;
    let sec: i64 = ti.next()?.parse().unwrap_or(0);
    let mut fs = String::new();
    for c in frac.chars().take(3) {
        if c.is_ascii_digit() {
            fs.push(c);
        }
    }
    while fs.len() < 3 {
        fs.push('0');
    }
    let ms: i64 = fs.parse().unwrap_or(0);
    let days = days_from_civil(y, m, d);
    Some(((days * 86_400 + h * 3_600 + mi * 60 + sec - offset_min * 60) * 1_000) + ms)
}

/// SHA1 hex of a string (used for the XSTS cache key, like prismarine's
/// `createHash`).
fn sha1_hex(input: &str) -> String {
    use sha1::Sha1;
    use sha1::Digest as _;
    let mut hasher = Sha1::new();
    hasher.update(input.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(40);
    for b in digest.iter() {
        out.push_str(&format!("{:02x}", b));
    }
    out
}

/// Random UUID v4 string (like prismarine's `crypto.randomUUID()`).
fn uuid_v4() -> String {
    use rand::RngExt as _;
    let b0: [u8; 8] = rand::rng().random();
    let b1: [u8; 8] = rand::rng().random();
    // Set the UUID v4 version (4) and RFC 4122 variant (10b) bits.
    let mut b = [0u8; 16];
    b[0..8].copy_from_slice(&b0);
    b[8..16].copy_from_slice(&b1);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let a = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
    let c = u16::from_be_bytes([b[4], b[5]]);
    let d = u16::from_be_bytes([b[6], b[7]]);
    let e = u16::from_be_bytes([b[8], b[9]]);
    let f = u64::from_be_bytes([0, 0, 0, 0, b[10], b[11], b[12], b[13]]);
    format!("{:08x}-{:04x}-{:04x}-{:04x}-{:012x}", a, c, d, e, f)
}

/// The XSTS token data for a given relying party.
#[derive(Clone)]
struct XstsData {
    user_hash: String,
    user_xuid: String,
    xsts_token: String,
}

// ---------------------------------------------------------------------------
// AuthManager
// ---------------------------------------------------------------------------

struct DeviceCode {
    user_code: String,
    verification_uri: String,
    device_code: String,
    interval: u64,
    expires_in: i64,
    cookie: String,
}

enum PollOutcome {
    Got(Value),
    Cancelled,
    TimedOut,
    Failed(String),
}

pub struct AuthManager {
    cache_path: PathBuf,
    /// The whole token cache (mirrors prismarine-auth's FileCache objects).
    pub cache: Value,
    signing_key: SigningKey,
    jwk: Value,
    client: reqwest::blocking::Client,
}

impl AuthManager {
    /// Load (or create) the token cache in `<working_dir>/auth/cache.json`
    /// and generate a fresh ephemeral EC key for request signing.
    pub fn new(working_dir: &Path) -> AuthManager {
        let cache_path = working_dir.join("auth").join("cache.json");
        let cache = fs::read_to_string(&cache_path)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .unwrap_or_else(|| json!({}));

        let signing_key = SigningKey::generate();
        let point = signing_key.verifying_key().to_sec1_point(false);
        let bytes = point.as_bytes(); // 0x04 || X(32) || Y(32)
        let jwk = json!({
            "crv": "P-256",
            "x": URL_SAFE_NO_PAD.encode(&bytes[1..33]),
            "y": URL_SAFE_NO_PAD.encode(&bytes[33..65]),
            "kty": "EC",
            "alg": "ES256",
            "use": "sig",
        });

        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .unwrap_or_else(|_| reqwest::blocking::Client::new());

        AuthManager {
            cache_path,
            cache,
            signing_key,
            jwk,
            client,
        }
    }

    pub fn save(&self) {
        if let Some(parent) = self.cache_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(&self.cache_path, serde_json::to_string_pretty(&self.cache).unwrap_or_default());
    }

    /// Drop every cached token (logout).
    pub fn logout(&mut self) {
        self.cache = json!({});
        let _ = fs::remove_file(&self.cache_path);
    }

    // ------------------------------------------------------------------
    // Cached-account access (used at startup and for launching)
    // ------------------------------------------------------------------

    /// Return the cached account if a still-valid Minecraft token exists.
    pub fn cached_account(&self) -> Option<Account> {
        let mca = self.cache.get("mca")?;
        let access_token = mca.get("access_token")?.as_str()?.to_string();
        let obtained = mca.get("obtainedOn")?.as_i64()?;
        let expires_in = mca.get("expires_in").and_then(|v| v.as_i64()).unwrap_or(86_400);
        if obtained + expires_in.saturating_mul(1_000) <= now_ms() + 1_000 {
            return None;
        }
        let username = self
            .cache
            .get("profile")
            .and_then(|p| p.get("name"))
            .and_then(|v| v.as_str())
            .or_else(|| {
                mca.get("username").and_then(|v| v.as_str())
            })
            .unwrap_or("")
            .to_string();
        let uuid = self
            .cache
            .get("profile")
            .and_then(|p| p.get("id"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| crate::utils::offline_uuid(&username));
        let xuid = self
            .cache
            .get("account")
            .and_then(|a| a.get("xuid"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        Some(Account {
            username,
            uuid,
            access_token,
            xuid,
        })
    }

    /// Silently renew the whole session using cached tokens (no device-code
    /// screen). Returns the refreshed account, or `None` on failure (e.g. the
    /// refresh token also expired and a full sign-in is required).
    pub fn silent_reauth(&mut self) -> Option<Account> {
        if self.cached_account().is_some() {
            return self.cached_account();
        }
        self.ensure_msa_token()?;
        let xsts = self.ensure_xsts(MC_JAVA_XSTS_RELYING_PARTY).ok()?;
        self.get_minecraft_token(&xsts).ok()?;
        self.cached_account()
    }

    // ------------------------------------------------------------------
    // MSA (Microsoft account) tokens
    // ------------------------------------------------------------------

    fn cached_msa_access_token(&self) -> Option<String> {
        let t = self.cache.get("token")?;
        let at = t.get("access_token")?.as_str()?;
        let obtained = t.get("obtainedOn")?.as_i64()?;
        let expires_in = t.get("expires_in").and_then(|v| v.as_i64()).unwrap_or(0);
        if obtained + expires_in.saturating_mul(1_000) > now_ms() + 1_000 {
            Some(at.to_string())
        } else {
            None
        }
    }

    /// Return a valid MSA access token, refreshing silently via the cached
    /// refresh token when possible. `None` means a full device-code login is
    /// required.
    fn ensure_msa_token(&mut self) -> Option<String> {
        if let Some(at) = self.cached_msa_access_token() {
            return Some(at);
        }
        let refresh_token = self
            .cache
            .get("token")
            .and_then(|t| t.get("refresh_token"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())?;

        let body = [
            ("scope", MSA_SCOPES),
            ("client_id", MSA_CLIENT_ID),
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token.as_str()),
        ];
        let res = self
            .client
            .post(LIVE_TOKEN_URL)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .form(&body)
            .send();
        match res {
            Ok(r) if r.status().is_success() => {
                let v: Value = r.json().ok()?;
                self.cache_msa_response(&v);
                self.save();
                v.get("access_token")?.as_str().map(|s| s.to_string())
            }
            _ => None,
        }
    }

    fn cache_msa_response(&mut self, v: &Value) {
        let mut obj = serde_json::Map::new();
        if let Some(m) = v.as_object() {
            for (k, val) in m {
                obj.insert(k.clone(), val.clone());
            }
        }
        obj.insert("obtainedOn".to_string(), json!(now_ms()));
        self.cache["token"] = Value::Object(obj);
    }

    fn request_device_code(&self) -> Result<DeviceCode, String> {
        let res = self
            .client
            .post(LIVE_DEVICE_CODE_URL)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .form(&[
                ("scope", MSA_SCOPES),
                ("client_id", MSA_CLIENT_ID),
                ("response_type", "device_code"),
            ])
            .send()
            .map_err(|e| format!("Failed to contact Microsoft: {}", e))?;

        let status = res.status();
        let cookie = res
            .headers()
            .get_all("set-cookie")
            .into_iter()
            .next()
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split(';').next())
            .unwrap_or("")
            .to_string();
        let text = res.text().unwrap_or_default();
        if !status.is_success() {
            return Err(format!("Failed to request a device code (HTTP {})", status.as_u16()));
        }
        let v: Value =
            serde_json::from_str(&text).map_err(|_| "Failed to parse the device code response".to_string())?;

        let get = |key: &str| {
            v.get(key)
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string()
        };
        Ok(DeviceCode {
            user_code: get("user_code"),
            verification_uri: get("verification_uri"),
            device_code: get("device_code"),
            interval: v.get("interval").and_then(|x| x.as_u64()).unwrap_or(5).max(1),
            expires_in: v.get("expires_in").and_then(|x| x.as_i64()).unwrap_or(900),
            cookie,
        })
    }

    fn poll_device_code(&self, dc: &DeviceCode, cancel: &AtomicBool) -> PollOutcome {
        let deadline = now_ms() + dc.expires_in.saturating_mul(1_000) - 100;
        let url = format!("{}?client_id={}", LIVE_TOKEN_URL, MSA_CLIENT_ID);
        // Per OAuth device flow, `slow_down` means the client is polling too
        // fast: back off by 5s from the advertised interval.
        let mut interval = dc.interval.max(1);

        loop {
            if cancel.load(Ordering::SeqCst) {
                return PollOutcome::Cancelled;
            }
            // Sleep for the polling interval, checking for cancellation and
            // expiry in small steps so the UI stays responsive.
            let start = now_ms();
            loop {
                if now_ms() >= deadline {
                    return PollOutcome::TimedOut;
                }
                if cancel.load(Ordering::SeqCst) {
                    return PollOutcome::Cancelled;
                }
                if now_ms() - start >= (interval as i64) * 1_000 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(250));
            }

            let res = self
                .client
                .post(&url)
                .header("Content-Type", "application/x-www-form-urlencoded")
                .header("Cookie", &dc.cookie)
                .form(&[
                    ("client_id", MSA_CLIENT_ID),
                    ("device_code", dc.device_code.as_str()),
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ])
                .send();

            match res {
                Ok(r) => {
                    let v: Value = match r.json() {
                        Ok(v) => v,
                        Err(_) => continue, // non-JSON body: keep polling
                    };
                    if let Some(err) = v.get("error").and_then(|e| e.as_str()) {
                        match err {
                            "authorization_pending" => continue,
                            "slow_down" => {
                                interval += 5;
                                continue;
                            }
                            other => {
                                let desc = v
                                    .get("error_description")
                                    .and_then(|d| d.as_str())
                                    .unwrap_or("");
                                return PollOutcome::Failed(format!(
                                    "Failed to acquire the authorization code ({}) - {}",
                                    other, desc
                                ));
                            }
                        }
                    }
                    if v.get("access_token").is_some() {
                        return PollOutcome::Got(v);
                    }
                }
                Err(_) => continue, // transient network error: keep polling
            }
        }
    }

    // ------------------------------------------------------------------
    // Xbox Live tokens
    // ------------------------------------------------------------------

    /// Sign a policy-1 request (Microsoft's Xbox Live scheme) and return the
    /// base64 signature header, exactly like prismarine-auth's `sign()`.
    fn sign_request(&self, url: &str, auth_token: &str, payload: &str) -> String {
        // Only the path (+ query) of the URL is signed.
        let after_scheme = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
        let path = match after_scheme.split_once('/') {
            Some((_, p)) => format!("/{}", p),
            None => "/".to_string(),
        };
        let path = path.split('?').next().unwrap_or(&path).to_string();

        let ts = windows_timestamp();
        let mut buf: Vec<u8> = Vec::with_capacity(32 + payload.len());
        buf.extend_from_slice(&[0, 0, 0, 1]); // policy version, big endian
        buf.push(0);
        buf.extend_from_slice(&ts.to_be_bytes());
        buf.push(0); // NUL terminator
        buf.extend_from_slice(b"POST\0");
        buf.extend_from_slice(path.as_bytes());
        buf.push(0);
        buf.extend_from_slice(auth_token.as_bytes());
        buf.push(0);
        buf.extend_from_slice(payload.as_bytes());
        buf.push(0);

        let digest = Sha256::digest(&buf);
        let sig: p256::ecdsa::Signature = self
            .signing_key
            .sign_prehash(&digest)
            .expect("ECDSA P-256 signing failed");
        let (r, s) = sig.split_bytes(); // IEEE P1363: r || s, 32 bytes each

        let mut header = Vec::with_capacity(12 + 64);
        header.extend_from_slice(&[0, 0, 0, 1]); // policy version
        header.extend_from_slice(&ts.to_be_bytes());
        header.extend_from_slice(&r);
        header.extend_from_slice(&s);
        STANDARD.encode(header)
    }

    fn cached_xbl_token(&self, key: &str) -> Option<String> {
        let t = self.cache.get(key)?;
        let not_after = t.get("NotAfter")?.as_str()?;
        if iso_to_epoch_ms(not_after)? > now_ms() + 1_000 {
            t.get("Token").and_then(|v| v.as_str()).map(|s| s.to_string())
        } else {
            None
        }
    }

    fn post_xbl(&self, url: &str, payload: &Value, contract_version: &str, header_name: &str) -> Result<Value, String> {
        let body = payload.to_string();
        let signature = self.sign_request(url, "", &body);
        let res = self
            .client
            .post(url)
            .header("Cache-Control", "no-store, must-revalidate, no-cache")
            .header("x-xbl-contract-version", contract_version)
            .header(header_name, signature)
            .header("Content-Type", "application/json")
            .header("accept", "application/json")
            .body(body)
            .send()
            .map_err(|e| format!("Xbox Live request failed: {}", e))?;

        let status = res.status();
        let xerr_hdr = res
            .headers()
            .get("x-err")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<i64>().ok());
        let text = res.text().unwrap_or_default();
        if !status.is_success() {
            let xerr = xerr_hdr.or_else(|| {
                serde_json::from_str::<Value>(&text)
                    .ok()
                    .and_then(|v| v.get("XErr").and_then(|x| x.as_i64()))
            });
            return Err(match xerr.and_then(xbox_error_message) {
                Some(m) => m.to_string(),
                None => match xerr {
                    Some(code) => format!(
                        "Xbox Live authentication failed to obtain a token. XErr: {}{}",
                        code,
                        if text.is_empty() { String::new() } else { format!("\n{}", text) }
                    ),
                    None => format!("HTTP {} {}", status.as_u16(), text),
                },
            });
        }
        serde_json::from_str(&text).map_err(|_| format!("Failed to parse Xbox Live response: {}", text))
    }

    fn get_user_token(&mut self, msa_token: &str) -> Result<String, String> {
        let payload = json!({
            "RelyingParty": "http://auth.xboxlive.com",
            "TokenType": "JWT",
            "Properties": {
                "AuthMethod": "RPS",
                "SiteName": "user.auth.xboxlive.com",
                "RpsTicket": format!("t={}", msa_token),
            }
        });
        let ret = self.post_xbl(XBL_USER_AUTH, &payload, "2", "signature")?;
        self.cache["userToken"] = ret.clone();
        self.save();
        ret.get("Token").and_then(|v| v.as_str()).map(|s| s.to_string())
            .ok_or_else(|| "Xbox Live user token missing from response".to_string())
    }

    fn get_device_token(&mut self) -> Result<String, String> {
        let payload = json!({
            "Properties": {
                "AuthMethod": "ProofOfPossession",
                "Id": format!("{{{}}}", uuid_v4()),
                "DeviceType": "Nintendo",
                "SerialNumber": format!("{{{}}}", uuid_v4()),
                "Version": "0.0.0",
                "ProofKey": self.jwk,
            },
            "RelyingParty": "http://auth.xboxlive.com",
            "TokenType": "JWT",
        });
        let ret = self.post_xbl(XBL_DEVICE_AUTH, &payload, "1", "Signature")?;
        self.cache["deviceToken"] = ret.clone();
        self.save();
        ret.get("Token").and_then(|v| v.as_str()).map(|s| s.to_string())
            .ok_or_else(|| "Xbox Live device token missing from response".to_string())
    }

    fn get_title_token(&mut self, msa_token: &str, device_token: &str) -> Result<String, String> {
        let payload = json!({
            "Properties": {
                "AuthMethod": "RPS",
                "DeviceToken": device_token,
                "RpsTicket": format!("t={}", msa_token),
                "SiteName": "user.auth.xboxlive.com",
                "ProofKey": self.jwk,
            },
            "RelyingParty": "http://auth.xboxlive.com",
            "TokenType": "JWT",
        });
        let ret = self.post_xbl(XBL_TITLE_AUTH, &payload, "1", "Signature")?;
        self.cache["titleToken"] = ret.clone();
        self.save();
        ret.get("Token").and_then(|v| v.as_str()).map(|s| s.to_string())
            .ok_or_else(|| "Xbox Live title token missing from response".to_string())
    }

    fn xsts_cache_key(relying_party: &str) -> String {
        format!("xsts_{}", sha1_hex(relying_party))
    }

    fn cached_xsts(&self, relying_party: &str) -> Option<XstsData> {
        let t = self.cache.get(Self::xsts_cache_key(relying_party))?;
        let expires_on = t.get("expiresOnMs")?.as_i64()?;
        if expires_on <= now_ms() + 1_000 {
            return None;
        }
        Some(XstsData {
            user_hash: t.get("userHash")?.as_str()?.to_string(),
            user_xuid: t.get("userXUID").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            xsts_token: t.get("XSTSToken")?.as_str()?.to_string(),
        })
    }

    fn get_xsts_token(&mut self, relying_party: &str, user_token: &str, device_token: &str, title_token: &str) -> Result<XstsData, String> {
        let payload = json!({
            "RelyingParty": relying_party,
            "TokenType": "JWT",
            "Properties": {
                "UserTokens": [user_token],
                "DeviceToken": device_token,
                "TitleToken": title_token,
                "ProofKey": self.jwk,
                "SandboxId": "RETAIL",
            }
        });
        let ret = self.post_xbl(XBL_XSTS_AUTH, &payload, "1", "Signature")?;

        let xui = ret
            .get("DisplayClaims")
            .and_then(|d| d.get("xui"))
            .and_then(|x| x.get(0));
        let xsts_token = ret.get("Token").and_then(|v| v.as_str()).unwrap_or("").to_string();
        if xsts_token.is_empty() {
            return Err("Xbox Live XSTS token missing from response".to_string());
        }
        let data = XstsData {
            user_hash: xui.and_then(|x| x.get("uhs")).and_then(|v| v.as_str()).unwrap_or("").to_string(),
            user_xuid: xui.and_then(|x| x.get("xid")).and_then(|v| v.as_str()).unwrap_or("").to_string(),
            xsts_token,
        };

        self.cache[Self::xsts_cache_key(relying_party)] = json!({
            "userHash": data.user_hash,
            "userXUID": data.user_xuid,
            "XSTSToken": data.xsts_token,
            "expiresOnMs": iso_to_epoch_ms(
                ret.get("NotAfter").and_then(|v| v.as_str()).unwrap_or("")
            ).unwrap_or(0),
        });
        self.save();
        Ok(data)
    }

    /// Ensure we hold valid user/device/title tokens plus an XSTS token for
    /// the given relying party, using cached values whenever possible.
    fn ensure_xsts(&mut self, relying_party: &str) -> Result<XstsData, String> {
        if let Some(x) = self.cached_xsts(relying_party) {
            return Ok(x);
        }
        let msa = self
            .ensure_msa_token()
            .ok_or_else(|| "Microsoft session expired; please sign in again.".to_string())?;

        let ut = match self.cached_xbl_token("userToken") {
            Some(t) => t,
            None => self.get_user_token(&msa)?,
        };
        let dt = match self.cached_xbl_token("deviceToken") {
            Some(t) => t,
            None => self.get_device_token()?,
        };
        let tt = match self.cached_xbl_token("titleToken") {
            Some(t) => t,
            None => self.get_title_token(&msa, &dt)?,
        };
        self.get_xsts_token(relying_party, &ut, &dt, &tt)
    }

    // ------------------------------------------------------------------
    // Minecraft Java token + profile
    // ------------------------------------------------------------------

    fn cached_mca_token(&self) -> Option<String> {
        let mca = self.cache.get("mca")?;
        let at = mca.get("access_token")?.as_str()?;
        let obtained = mca.get("obtainedOn")?.as_i64()?;
        let expires_in = mca.get("expires_in").and_then(|v| v.as_i64()).unwrap_or(86_400);
        if obtained + expires_in.saturating_mul(1_000) > now_ms() + 1_000 {
            Some(at.to_string())
        } else {
            None
        }
    }

    fn get_minecraft_token(&mut self, xsts: &XstsData) -> Result<String, String> {
        if let Some(t) = self.cached_mca_token() {
            return Ok(t);
        }
        let res = self
            .client
            .post(MC_LOGIN_WITH_XBOX)
            .header("Content-Type", "application/json")
            .header("User-Agent", HTTP_AGENT)
            .body(json!({ "identityToken": format!("XBL3.0 x={};{}", xsts.user_hash, xsts.xsts_token) }).to_string())
            .send()
            .map_err(|e| format!("Minecraft login failed: {}", e))?;

        let status = res.status();
        let text = res.text().unwrap_or_default();
        if !status.is_success() {
            return Err(format!("Minecraft login failed (HTTP {}): {}", status.as_u16(), text));
        }
        let v: Value = serde_json::from_str(&text)
            .map_err(|_| format!("Failed to parse the Minecraft login response: {}", text))?;

        let token = v.get("access_token").and_then(|x| x.as_str()).unwrap_or("").to_string();
        if token.is_empty() {
            return Err("Minecraft login response contained no access token".to_string());
        }

        let mut obj = serde_json::Map::new();
        if let Some(m) = v.as_object() {
            for (k, val) in m {
                obj.insert(k.clone(), val.clone());
            }
        }
        obj.insert("obtainedOn".to_string(), json!(now_ms()));
        self.cache["mca"] = Value::Object(obj);
        self.save();
        Ok(token)
    }

    /// Fetch the Minecraft profile (id + name) for the access token.
    fn fetch_profile(&self, access_token: &str) -> Option<Value> {
        let res = self
            .client
            .get(MC_PROFILE_URL)
            .header("Authorization", format!("Bearer {}", access_token))
            .header("User-Agent", HTTP_AGENT)
            .send()
            .ok()?;
        if !res.status().is_success() {
            return None;
        }
        let v: Value = res.json().ok()?;
        Some(v)
    }
}

// ---------------------------------------------------------------------------
// Full login flow (runs on a background thread)
// ---------------------------------------------------------------------------

/// Run the whole login flow, updating `state` as it progresses. The returned
/// LoginState is the final state (Done / Cancelled / Failed).
pub fn perform_login(
    manager: &Arc<Mutex<AuthManager>>,
    state: &Arc<Mutex<LoginState>>,
    cancel: &Arc<AtomicBool>,
) -> LoginState {
    let set = |phase: Phase| {
        if let Ok(mut st) = state.lock() {
            st.phase = phase;
        }
    };

    let mut mgr = manager.lock().unwrap_or_else(|e| e.into_inner());

    // 1. MSA token: cached access token, silent refresh, or device-code login.
    let msa_ready = mgr.ensure_msa_token().is_some();
    if !msa_ready {
        set(Phase::Requesting);
        let dc = match mgr.request_device_code() {
            Ok(dc) => dc,
            Err(e) => {
                drop(mgr);
                return LoginState {
                    phase: Phase::Failed,
                    account: None,
                    error: Some(e),
                };
            }
        };

        set(Phase::WaitingForCode {
            user_code: dc.user_code.clone(),
            verification_uri: dc.verification_uri.clone(),
        });

        // Try to open the verification page in the user's browser (like most
        // launchers do); failure is harmless.
        {
            let url = dc.verification_uri.clone();
            std::thread::spawn(move || crate::utils::open_url(&url));
        }

        set(Phase::Polling {
            user_code: dc.user_code.clone(),
            verification_uri: dc.verification_uri.clone(),
        });
        match mgr.poll_device_code(&dc, cancel) {
            PollOutcome::Got(v) => {
                mgr.cache_msa_response(&v);
                mgr.save();
            }
            PollOutcome::Cancelled => {
                drop(mgr);
                return LoginState {
                    phase: Phase::Cancelled,
                    account: None,
                    error: None,
                };
            }
            PollOutcome::TimedOut => {
                drop(mgr);
                return LoginState {
                    phase: Phase::Failed,
                    account: None,
                    error: Some("Authentication failed, timed out".to_string()),
                };
            }
            PollOutcome::Failed(e) => {
                drop(mgr);
                return LoginState {
                    phase: Phase::Failed,
                    account: None,
                    error: Some(e),
                };
            }
        }
    }

    // 2. Xbox Live chain (user/device/title -> XSTS), cached when possible.
    set(Phase::ObtainingXbox);
    let xsts = match mgr.ensure_xsts(MC_JAVA_XSTS_RELYING_PARTY) {
        Ok(x) => x,
        Err(e) => {
            drop(mgr);
            return LoginState {
                phase: Phase::Failed,
                account: None,
                error: Some(e),
            };
        }
    };

    // 3. Minecraft Java token.
    set(Phase::ObtainingMinecraft);
    let access_token = match mgr.get_minecraft_token(&xsts) {
        Ok(t) => t,
        Err(e) => {
            drop(mgr);
            return LoginState {
                phase: Phase::Failed,
                account: None,
                error: Some(e),
            };
        }
    };

    // 4. Profile (best effort — the game can still launch without it).
    let profile = mgr.fetch_profile(&access_token);
    let username = profile
        .as_ref()
        .and_then(|p| p.get("name"))
        .and_then(|v| v.as_str())
        .or_else(|| {
            mgr.cache
                .get("mca")
                .and_then(|m| m.get("username"))
                .and_then(|v| v.as_str())
        })
        .unwrap_or("")
        .to_string();
    let uuid = profile
        .as_ref()
        .and_then(|p| p.get("id"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let uuid = if uuid.is_empty() {
        crate::utils::offline_uuid(&username)
    } else {
        uuid
    };

    if let Some(p) = profile {
        mgr.cache["profile"] = p;
    }
    mgr.cache["account"] = json!({ "xuid": xsts.user_xuid, "userHash": xsts.user_hash });
    mgr.save();

    LoginState {
        phase: Phase::Done,
        account: Some(Account {
            username,
            uuid,
            access_token,
            xuid: xsts.user_xuid,
        }),
        error: None,
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_iso_parsing() {
        assert_eq!(iso_to_epoch_ms("2026-01-02T03:04:05Z"), Some(1767323045000));
        assert_eq!(iso_to_epoch_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(iso_to_epoch_ms("2024-06-01T12:00:00.123Z"), Some(1717243200123));
        assert_eq!(iso_to_epoch_ms("garbage"), None);
        // Numeric offsets are applied (local time minus offset = UTC).
        assert_eq!(iso_to_epoch_ms("2026-01-02T05:04:05+02:00"), Some(1767323045000));
        assert_eq!(iso_to_epoch_ms("2026-01-01T22:04:05-05:00"), Some(1767323045000));
        assert_eq!(iso_to_epoch_ms("2026-01-02T03:04:05.500+00:00"), Some(1767323045500));
    }

    #[test]
    fn test_uuid_v4_shape() {
        let u = uuid_v4();
        assert_eq!(u.len(), 36);
        assert_eq!(u.as_bytes()[14], b'4'); // version
        let variant = u.as_bytes()[19];
        assert!(matches!(variant, b'8' | b'9' | b'a' | b'b'));
    }

    #[test]
    fn test_sign_request_layout() {
        let mgr = AuthManager::new(Path::new("/tmp"));
        let sig = mgr.sign_request("https://user.auth.xboxlive.com/user/authenticate", "", "{}");
        let header = STANDARD.decode(&sig).expect("valid base64");
        assert_eq!(header.len(), 12 + 64);
        assert_eq!(&header[0..4], &[0, 0, 0, 1]); // policy version
        // Timestamp must be a plausible windows time (year 2020+): > 1.3e17
        let ts = u64::from_be_bytes([
            header[4], header[5], header[6], header[7],
            header[8], header[9], header[10], header[11],
        ]);
        assert!(ts > 133_000_000_000_000_000);
    }
}
