use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, State, WindowEvent};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};

const IMAGE_EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "png", "gif", "webp", "bmp", "heic", "heif", "tiff", "svg",
];

const KEYRING_SERVICE: &str = "com.eseidel.symmich";

/// True for hosts that only make sense on a home network, where plain http is
/// tolerable: localhost, private and link-local addresses, and local names.
fn is_local_host(host: &reqwest::Url) -> bool {
    match host.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        Some(url::Host::Ipv6(ip)) => {
            let seg = ip.segments()[0];
            ip.is_loopback() || (seg & 0xfe00) == 0xfc00 || (seg & 0xffc0) == 0xfe80
        }
        Some(url::Host::Domain(name)) => {
            let name = name.trim_end_matches('.').to_ascii_lowercase();
            !name.contains('.')
                || name == "localhost"
                || [".local", ".lan", ".home", ".internal", ".home.arpa", ".localhost"]
                    .iter()
                    .any(|suffix| name.ends_with(suffix))
        }
        None => false,
    }
}

/// Checks and normalizes the server URL the password will be sent to. Only
/// https is allowed on the open internet; plain http is accepted for servers
/// on the local network only.
fn normalize_server_url(raw: &str) -> Result<String, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("Enter your Immich server URL.".to_string());
    }
    let url = reqwest::Url::parse(raw)
        .map_err(|_| format!("'{}' isn't a valid URL. It should look like https://immich.example.com", raw))?;
    if url.host_str().is_none() || !url.username().is_empty() || url.password().is_some() {
        return Err("The server URL needs a host name, without a user name or password in it.".to_string());
    }
    match url.scheme() {
        "https" => {}
        "http" if is_local_host(&url) => {}
        "http" => {
            return Err("The server URL must start with https:// so your password and photos are encrypted. Plain http:// only works for servers on your home network.".to_string())
        }
        _ => return Err("The server URL must start with https://".to_string()),
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

/// Immich asset ids are UUIDs; anything else from the server is refused so it
/// can never become part of a file name or an unexpected URL path.
fn valid_asset_id(id: &str) -> bool {
    id.len() == 36
        && id.char_indices().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// A file name from the server that is safe to create inside the sync folder:
/// a plain image file name with no path parts, hidden-file dot or characters
/// Windows reserves.
fn safe_image_file_name(name: &str) -> Option<String> {
    let base = Path::new(name).file_name()?.to_str()?;
    let base = base.rsplit(['/', '\\']).next()?.trim();
    if base.is_empty()
        || base.starts_with('.')
        || base.len() > 200
        || base.chars().any(|c| c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
        || !is_image_path(Path::new(base))
    {
        return None;
    }
    Some(base.to_string())
}

/// Saves the password in the system's password store (Windows Credential
/// Manager, macOS Keychain, or the Secret Service on Linux).
fn save_password_to_keyring(email: &str, password: &str) -> Result<(), String> {
    keyring::Entry::new(KEYRING_SERVICE, email)
        .and_then(|entry| entry.set_password(password))
        .map_err(|e| {
            tracing::warn!("failed to save credentials to keyring: {}", e);
            e.to_string()
        })
}

fn load_password_from_keyring(email: &str) -> Option<String> {
    if email.is_empty() {
        return None;
    }
    keyring::Entry::new(KEYRING_SERVICE, email)
        .ok()?
        .get_password()
        .ok()
}

fn delete_password_from_keyring(email: &str) {
    if email.is_empty() {
        return;
    }
    if let Ok(entry) = keyring::Entry::new(KEYRING_SERVICE, email) {
        let _ = entry.delete_credential();
    }
}

fn default_true() -> bool {
    true
}

/// Passed by the login item so Symmich starts quietly in the tray.
const AUTOSTART_ARG: &str = "--minimized";

fn default_close_behavior() -> String {
    "hide".to_string()
}

#[derive(Serialize, Deserialize, Clone)]
struct Settings {
    server_url: String,
    email: String,
    album_name: String,
    local_folder: String,
    album_id: Option<String>,
    scan_frequency_minutes: u64,
    /// Subfolder levels below `local_folder` to include; 0 = that folder only.
    #[serde(default)]
    scan_depth: u32,
    #[serde(default = "default_close_behavior")]
    close_behavior: String,
    /// Keep the password in the system's password store so Symmich signs in
    /// by itself next time.
    #[serde(default = "default_true")]
    remember_password: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            server_url: String::new(),
            email: String::new(),
            album_name: String::new(),
            local_folder: String::new(),
            album_id: None,
            scan_frequency_minutes: 30,
            scan_depth: 0,
            close_behavior: default_close_behavior(),
            remember_password: true,
        }
    }
}

impl Settings {
    fn load(app: &AppHandle) -> Self {
        let path = settings_path(app);
        fs::read_to_string(path)
            .ok()
            .and_then(|contents| serde_json::from_str(&contents).ok())
            .unwrap_or_else(|| Self::first_run_default(app))
    }

    /// Used when there's no settings file yet (first launch). Defaults the
    /// sync folder to the user's Pictures directory so there's a sensible
    /// starting point instead of an empty field.
    fn first_run_default(app: &AppHandle) -> Self {
        let mut settings = Self::default();
        if let Ok(dir) = app.path().picture_dir() {
            settings.local_folder = dir.to_string_lossy().to_string();
        }
        settings
    }

    fn save(&self, app: &AppHandle) -> Result<(), String> {
        let path = settings_path(app);
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let json = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        fs::write(path, json).map_err(|e| e.to_string())
    }
}

fn settings_path(app: &AppHandle) -> std::path::PathBuf {
    app.path()
        .app_config_dir()
        .map(|dir| dir.join("settings.json"))
        .unwrap_or_else(|_| std::path::PathBuf::from("settings.json"))
}

#[derive(Serialize, Clone, Default)]
struct ScanStatus {
    running: bool,
    last_run: Option<String>,
    uploaded: usize,
    total: usize,
    /// Files the last scan couldn't upload; the reasons are in `sync_diff`.
    failed: usize,
    error: Option<String>,
}

#[derive(Serialize, Clone)]
struct ScanResult {
    uploaded: usize,
    total: usize,
    failed: usize,
}

#[derive(Serialize, Clone)]
struct PullResult {
    downloaded: usize,
    skipped: usize,
    total: usize,
}

#[derive(Serialize, Clone, Default)]
struct SyncDiff {
    local_count: usize,
    remote_count: usize,
    local_only: Vec<String>,
    remote_only: Vec<String>,
    synced: Vec<String>,
    conflicts: Vec<Conflict>,
    /// Every local file that isn't in the album yet, with a plain-language
    /// reason why.
    not_synced: Vec<NotSynced>,
}

#[derive(Serialize, Clone)]
struct NotSynced {
    file: String,
    reason: String,
}

#[derive(Serialize, Clone)]
struct Conflict {
    file: String,
    local_checksum: String,
    remote_checksum: String,
}

#[derive(Serialize, Clone)]
struct ResolveResult {
    action: String,
    file: String,
}

#[derive(Serialize, Deserialize, Clone)]
struct PulledAsset {
    asset_id: String,
    file_name: String,
}

#[derive(Serialize, Deserialize, Clone, Default)]
struct Manifest {
    assets: Vec<PulledAsset>,
}

impl Manifest {
    fn load(folder: &str) -> Self {
        let path = Path::new(folder).join(".symmich.json");
        fs::read_to_string(path)
            .ok()
            .and_then(|contents| serde_json::from_str(&contents).ok())
            .unwrap_or_default()
    }

    fn save(&self, folder: &str) -> Result<(), String> {
        let path = Path::new(folder).join(".symmich.json");
        let json = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        fs::write(path, json).map_err(|e| e.to_string())
    }

    fn contains_asset(&self, asset_id: &str) -> bool {
        self.assets.iter().any(|a| a.asset_id == asset_id)
    }
}

struct ScanSnapshot {
    album_name: String,
    album_id: Option<String>,
    local_folder: String,
    scan_depth: u32,
}

struct Session {
    server_url: String,
    email: String,
    token: String,
    password: String,
    album_name: String,
    album_id: Option<String>,
    local_folder: String,
    scan_frequency_minutes: u64,
    scan_depth: u32,
    close_behavior: String,
    remember_password: bool,
    scan_running: bool,
    last_scan: Option<String>,
    last_scan_count: usize,
    last_scan_total: usize,
    last_scan_error: Option<String>,
    /// Why each file failed in the last scan, by full path.
    upload_failures: HashMap<String, String>,
}

impl Default for Session {
    fn default() -> Self {
        Self {
            server_url: String::new(),
            email: String::new(),
            token: String::new(),
            password: String::new(),
            album_name: String::new(),
            album_id: None,
            local_folder: String::new(),
            scan_frequency_minutes: 30,
            scan_depth: 0,
            close_behavior: default_close_behavior(),
            remember_password: true,
            scan_running: false,
            last_scan: None,
            last_scan_count: 0,
            last_scan_total: 0,
            last_scan_error: None,
            upload_failures: HashMap::new(),
        }
    }
}

impl Session {
    fn load(app: &AppHandle) -> Self {
        let settings = Settings::load(app);
        let password = if settings.remember_password {
            load_password_from_keyring(&settings.email).unwrap_or_default()
        } else {
            String::new()
        };
        Self {
            server_url: settings.server_url,
            email: settings.email,
            token: String::new(),
            password,
            album_name: settings.album_name,
            album_id: settings.album_id,
            local_folder: settings.local_folder,
            scan_frequency_minutes: settings.scan_frequency_minutes,
            scan_depth: settings.scan_depth,
            close_behavior: settings.close_behavior,
            remember_password: settings.remember_password,
            scan_running: false,
            last_scan: None,
            last_scan_count: 0,
            last_scan_total: 0,
            last_scan_error: None,
            upload_failures: HashMap::new(),
        }
    }
}

fn persist_settings(session: &Session, app: &AppHandle) -> Result<(), String> {
    settings_from_session(session).save(app)
}

fn settings_from_session(session: &Session) -> Settings {
    Settings {
        server_url: session.server_url.clone(),
        email: session.email.clone(),
        album_name: session.album_name.clone(),
        local_folder: session.local_folder.clone(),
        album_id: session.album_id.clone(),
        scan_frequency_minutes: session.scan_frequency_minutes,
        scan_depth: session.scan_depth,
        close_behavior: session.close_behavior.clone(),
        remember_password: session.remember_password,
    }
}

fn server_url(app: &AppHandle) -> String {
    let state = app.state::<Mutex<Session>>();
    let value = match state.lock() {
        Ok(session) => session.server_url.trim_end_matches('/').to_string(),
        Err(_) => String::new(),
    };
    value
}

// ---------- Commands: settings ----------

#[derive(Serialize, Clone)]
struct SessionInfo {
    server_url: String,
    email: String,
}

#[tauri::command]
fn get_session(state: State<'_, Mutex<Session>>) -> Result<Option<SessionInfo>, String> {
    let session = state.lock().map_err(|e| e.to_string())?;
    if session.password.is_empty() {
        Ok(None)
    } else {
        Ok(Some(SessionInfo {
            server_url: session.server_url.clone(),
            email: session.email.clone(),
        }))
    }
}

#[tauri::command]
fn get_settings(state: State<'_, Mutex<Session>>) -> Result<Settings, String> {
    let session = state.lock().map_err(|e| e.to_string())?;
    Ok(settings_from_session(&session))
}

#[derive(Serialize, Clone)]
struct SaveResult {
    /// The server or account changed, so the saved password was forgotten and
    /// the user has to sign in again.
    signed_out: bool,
}

#[tauri::command]
fn save_settings(
    app: AppHandle,
    state: State<'_, Mutex<Session>>,
    mut settings: Settings,
) -> Result<SaveResult, String> {
    settings.server_url = normalize_server_url(&settings.server_url)?;
    settings.email = settings.email.trim().to_string();

    let mut session = state.lock().map_err(|e| e.to_string())?;
    // Never send the saved password to a different server or for a different
    // account: changing either means signing in again.
    let server_changed = session.server_url.trim_end_matches('/') != settings.server_url;
    let signed_out = (server_changed || session.email != settings.email) && !session.password.is_empty();
    if server_changed || session.email != settings.email {
        delete_password_from_keyring(&session.email);
        session.password = String::new();
        session.token = String::new();
    }
    if server_changed {
        // album ids belong to the old server
        settings.album_id = None;
    }

    session.server_url = settings.server_url.clone();
    session.email = settings.email.clone();
    session.album_name = settings.album_name.clone();
    session.local_folder = settings.local_folder.clone();
    session.album_id = settings.album_id.clone();
    session.scan_frequency_minutes = settings.scan_frequency_minutes;
    session.scan_depth = settings.scan_depth;
    session.close_behavior = settings.close_behavior.clone();
    if session.remember_password != settings.remember_password && !session.password.is_empty() {
        if settings.remember_password {
            save_password_to_keyring(&session.email, &session.password)?;
        } else {
            // Stays signed in until Symmich quits, then asks again.
            delete_password_from_keyring(&session.email);
        }
    }
    session.remember_password = settings.remember_password;
    settings.save(&app)?;
    Ok(SaveResult { signed_out })
}

#[tauri::command]
fn get_scan_status(state: State<'_, Mutex<Session>>) -> Result<ScanStatus, String> {
    let session = state.lock().map_err(|e| e.to_string())?;
    Ok(ScanStatus {
        running: session.scan_running,
        last_run: session.last_scan.clone(),
        uploaded: session.last_scan_count,
        total: session.last_scan_total,
        failed: session.upload_failures.len(),
        error: session.last_scan_error.clone(),
    })
}

// ---------- Auth ----------

fn token_expiry(token: &str) -> Option<i64> {
    let mut parts = token.split('.');
    parts.next()?;
    let payload = parts.next()?;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('=').as_bytes())
        .ok()?;
    let value: serde_json::Value = serde_json::from_slice(&decoded).ok()?;
    value.get("exp").and_then(|e| e.as_i64())
}

fn token_expired(token: &str) -> bool {
    match token_expiry(token) {
        Some(exp) => {
            let now = chrono::Utc::now().timestamp();
            exp - 60 <= now
        }
        None => false,
    }
}

async fn relogin(app: &AppHandle) -> Result<String, String> {
    let (server_url, email, password) = {
        let state = app.state::<Mutex<Session>>();
        let session = state.lock().map_err(|e| e.to_string())?;
        (
            session.server_url.clone(),
            session.email.clone(),
            session.password.clone(),
        )
    };

    if email.is_empty() || password.is_empty() {
        return Err("Not logged in".to_string());
    }
    let server_url = normalize_server_url(&server_url)?;

    let client = reqwest::Client::new();
    let url = format!("{}/api/auth/login", server_url);
    let response = client
        .post(&url)
        .json(&serde_json::json!({ "email": email, "password": password }))
        .send()
        .await
        .map_err(|e| e.to_string())?;

    let status = response.status();
    let body = response.bytes().await.map_err(|e| e.to_string())?;
    let parsed: serde_json::Value =
        serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);

    if !status.is_success() {
        return Err(format!("Re-login failed with status {}: {}", status, parsed));
    }

    let token = parsed
        .get("accessToken")
        .and_then(|t| t.as_str())
        .unwrap_or_default()
        .to_string();
    if token.is_empty() {
        return Err("Re-login returned no token".to_string());
    }

    let state = app.state::<Mutex<Session>>();
    let mut session = state.lock().map_err(|e| e.to_string())?;
    session.token = token.clone();
    Ok(token)
}

async fn valid_token(app: &AppHandle) -> Result<String, String> {
    let token = {
        let state = app.state::<Mutex<Session>>();
        let session = state.lock().map_err(|e| e.to_string())?;
        session.token.clone()
    };

    if token.is_empty() || token_expired(&token) {
        return relogin(app).await;
    }
    Ok(token)
}

async fn api_json_request(
    app: &AppHandle,
    method: reqwest::Method,
    path: &str,
    body: Option<serde_json::Value>,
) -> Result<(reqwest::StatusCode, serde_json::Value), String> {
    let client = reqwest::Client::new();
    let url = format!("{}{}", server_url(app), path);

    for _ in 0..2 {
        let token = valid_token(app).await?;
        let mut request = client.request(method.clone(), &url).bearer_auth(&token);
        if let Some(b) = &body {
            request = request.json(b);
        }

        let response = request.send().await.map_err(|e| e.to_string())?;
        let status = response.status();
        let bytes = response.bytes().await.map_err(|e| e.to_string())?;
        let parsed: serde_json::Value =
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);

        if status == reqwest::StatusCode::UNAUTHORIZED {
            relogin(app).await?;
            continue;
        }

        return Ok((status, parsed));
    }

    Err("Unauthorized".to_string())
}

#[tauri::command]
async fn login(
    app: AppHandle,
    state: State<'_, Mutex<Session>>,
    url: String,
    email: String,
    password: String,
    remember: Option<bool>,
) -> Result<serde_json::Value, String> {
    let remember = remember.unwrap_or(true);
    let url = normalize_server_url(&url)?;
    let email = email.trim().to_string();
    let client = reqwest::Client::new();
    let full_url = format!("{}/api/auth/login", url);
    let payload = serde_json::json!({
        "email": email,
        "password": password
    });

    let response = client
        .post(&full_url)
        .json(&payload)
        .send()
        .await
        .map_err(|e| e.to_string())?;

    let status = response.status();
    let body = response.bytes().await.map_err(|e| e.to_string())?;
    let parsed: serde_json::Value =
        serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);

    if !status.is_success() {
        return Err(format!("Login failed with status {}: {}", status, parsed));
    }

    let token = parsed
        .get("accessToken")
        .and_then(|t| t.as_str())
        .unwrap_or_default()
        .to_string();
    if token.is_empty() {
        return Err("Login returned no token".to_string());
    }

    let mut session = state.lock().map_err(|e| e.to_string())?;
    if session.server_url.trim_end_matches('/') != url {
        // album ids belong to the old server
        session.album_id = None;
    }
    if session.email != email || !remember {
        delete_password_from_keyring(&session.email);
    }
    let mut parsed = parsed;
    if remember {
        // Signing in still works if the password store is unavailable; the
        // app just has to ask again next time, so tell the user why.
        if let Err(e) = save_password_to_keyring(&email, &password) {
            if let Some(obj) = parsed.as_object_mut() {
                obj.insert(
                    "symmichWarning".into(),
                    format!("Signed in, but your password couldn't be saved on this computer: {}", e).into(),
                );
            }
        }
    }
    session.remember_password = remember;
    session.server_url = url;
    session.email = email;
    session.password = password;
    session.token = token;
    persist_settings(&session, &app)?;

    Ok(parsed)
}

#[tauri::command]
async fn logout(app: AppHandle) -> Result<(), String> {
    // Forget the password on this computer first, so signing out works even
    // when the server can't be reached.
    let (token, server) = {
        let state = app.state::<Mutex<Session>>();
        let mut session = state.lock().map_err(|e| e.to_string())?;
        delete_password_from_keyring(&session.email);
        session.password = String::new();
        (std::mem::take(&mut session.token), session.server_url.clone())
    };

    // Then end the session on the server too, if there is one to end.
    if !token.is_empty() {
        if let Ok(server) = normalize_server_url(&server) {
            let _ = reqwest::Client::new()
                .post(format!("{}/api/auth/logout", server))
                .bearer_auth(token)
                .timeout(Duration::from_secs(10))
                .send()
                .await;
        }
    }
    Ok(())
}

// ---------- File scanning ----------

fn is_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|ext| IMAGE_EXTENSIONS.iter().any(|i| ext.eq_ignore_ascii_case(i)))
        .unwrap_or(false)
}

/// Lists images in `folder` and up to `depth` levels of subfolders. Hidden
/// folders and symlinked folders are skipped (the latter to avoid cycles).
fn scan_all_images(folder: &str, depth: u32) -> Result<Vec<String>, String> {
    let mut images = Vec::new();
    collect_images(Path::new(folder), depth, &mut images)?;
    images.sort();
    Ok(images)
}

fn collect_images(dir: &Path, depth: u32, images: &mut Vec<String>) -> Result<(), String> {
    let entries = fs::read_dir(dir).map_err(|e| e.to_string())?;

    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|e| e.to_string())?;
        if file_type.is_dir() {
            let hidden = entry.file_name().to_string_lossy().starts_with('.');
            if depth > 0 && !hidden {
                collect_images(&path, depth - 1, images)?;
            }
        } else if path.is_file() && is_image_path(&path) {
            if let Some(p) = path.to_str() {
                images.push(p.to_string());
            }
        }
    }

    Ok(())
}

/// Path of `file` relative to the sync folder, used to name files in the diff
/// and conflict lists so nested files can be told apart and written back.
fn relative_to(folder: &str, file: &str) -> String {
    Path::new(file)
        .strip_prefix(folder)
        .ok()
        .and_then(|p| p.to_str())
        .unwrap_or(file)
        .to_string()
}

#[tauri::command]
async fn find_images(app: AppHandle) -> Result<Vec<String>, String> {
    let (album_id, folder, depth) = {
        let state = app.state::<Mutex<Session>>();
        let session = state.lock().map_err(|e| e.to_string())?;
        (session.album_id.clone(), session.local_folder.clone(), session.scan_depth)
    };
    if folder.trim().is_empty() {
        return Err("No local folder set. Add one in Settings.".to_string());
    }

    match album_id {
        Some(id) if !id.is_empty() => images_pending_upload(&app, &id, &folder, depth).await,
        _ => scan_all_images(&folder, depth),
    }
}

fn file_sha1_hex(path: &str) -> Result<String, String> {
    let data = fs::read(path).map_err(|e| e.to_string())?;
    let mut hasher = sha1_smol::Sha1::new();
    hasher.update(&data);
    Ok(hasher.digest().to_string())
}

fn asset_checksum_hex(asset: &serde_json::Value) -> Option<String> {
    let checksum = asset.get("checksum").and_then(|c| c.as_str())?;
    let bytes = BASE64.decode(checksum.as_bytes()).ok()?;
    Some(hex::encode(bytes))
}

/// All assets in an album. Immich 3.4 dropped the `assets` array from the album
/// response (only `assetCount` remains), so assets are paged through the
/// metadata search instead, falling back to the album response for servers
/// that predate album filtering in search.
async fn fetch_album_assets(
    app: &AppHandle,
    album_id: &str,
) -> Result<Vec<serde_json::Value>, String> {
    match search_album_assets(app, album_id).await {
        Ok(assets) => Ok(assets),
        Err(search_err) => {
            if !valid_asset_id(album_id) {
                return Err(search_err);
            }
            let (status, parsed) = api_json_request(
                app,
                reqwest::Method::GET,
                &format!("/api/albums/{}", album_id),
                None,
            )
            .await?;
            if !status.is_success() {
                return Err(format!("Fetching album failed with status {}: {}", status, parsed));
            }
            match parsed.get("assets").and_then(|a| a.as_array()) {
                Some(assets) => Ok(assets.clone()),
                None => Err(search_err),
            }
        }
    }
}

async fn search_album_assets(
    app: &AppHandle,
    album_id: &str,
) -> Result<Vec<serde_json::Value>, String> {
    let mut assets = Vec::new();
    let mut page: u64 = 1;

    loop {
        // `albumIds`/`page` are deprecated in 3.2+ in favour of `filter`/`cursor`,
        // but still accepted, and they also work on older servers.
        let body = serde_json::json!({ "albumIds": [album_id], "page": page, "size": 1000 });
        let (status, parsed) =
            api_json_request(app, reqwest::Method::POST, "/api/search/metadata", Some(body)).await?;
        if !status.is_success() {
            return Err(format!("Searching album assets failed with status {}: {}", status, parsed));
        }

        let result = parsed
            .get("assets")
            .ok_or_else(|| "Unexpected search response".to_string())?;
        if let Some(items) = result.get("items").and_then(|i| i.as_array()) {
            assets.extend(items.iter().cloned());
        }

        let next = result.get("nextPage").and_then(|n| match n {
            serde_json::Value::String(s) => s.parse::<u64>().ok(),
            serde_json::Value::Number(n) => n.as_u64(),
            _ => None,
        });
        match next {
            Some(n) if n > page => page = n,
            _ => break,
        }
    }

    Ok(assets)
}

/// Local files whose content checksum doesn't match any asset already in the
/// remote album. Using the server's checksums (rather than a local manifest of
/// "files we remember uploading") means files uploaded before this function
/// existed, or from another machine, are correctly recognized as already
/// synced instead of being re-uploaded as duplicates.
async fn images_pending_upload(
    app: &AppHandle,
    album_id: &str,
    folder: &str,
    depth: u32,
) -> Result<Vec<String>, String> {
    let assets = fetch_album_assets(app, album_id).await?;
    let remote_checksums: std::collections::HashSet<String> =
        assets.iter().filter_map(asset_checksum_hex).collect();

    let mut pending = Vec::new();
    for file in scan_all_images(folder, depth)? {
        if !remote_checksums.contains(&file_sha1_hex(&file)?) {
            pending.push(file);
        }
    }
    Ok(pending)
}

// ---------- Albums ----------

async fn find_album_api(app: &AppHandle, album_name: &str) -> Result<Option<String>, String> {
    let (status, parsed) =
        api_json_request(app, reqwest::Method::GET, "/api/albums", None).await?;
    if !status.is_success() {
        return Err(format!("Fetching albums failed with status {}: {}", status, parsed));
    }

    let albums = parsed
        .as_array()
        .ok_or_else(|| "Unexpected response format".to_string())?;

    Ok(albums
        .iter()
        .find(|a| a.get("albumName").and_then(|n| n.as_str()) == Some(album_name))
        .and_then(|a| a.get("id").and_then(|i| i.as_str()))
        .map(|s| s.to_string()))
}

async fn create_album_api(app: &AppHandle, album_name: &str) -> Result<String, String> {
    let body = serde_json::json!({
        "albumName": album_name,
        "description": "Created via Symmich desktop sync client"
    });
    let (status, parsed) =
        api_json_request(app, reqwest::Method::POST, "/api/albums", Some(body)).await?;
    if !status.is_success() {
        return Err(format!("Creating album failed with status {}: {}", status, parsed));
    }

    parsed
        .get("id")
        .and_then(|i| i.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| "No album id in response".to_string())
}

async fn resolve_album(app: &AppHandle, album_name: &str) -> Result<String, String> {
    if let Some(id) = find_album_api(app, album_name).await? {
        return Ok(id);
    }
    create_album_api(app, album_name).await
}

#[tauri::command]
async fn create_album(
    app: AppHandle,
    state: State<'_, Mutex<Session>>,
) -> Result<String, String> {
    let album_name = {
        let session = state.lock().map_err(|e| e.to_string())?;
        session.album_name.clone()
    };
    if album_name.trim().is_empty() {
        return Err("Album name is empty".to_string());
    }

    let album_id = create_album_api(&app, &album_name).await?;

    let mut session = state.lock().map_err(|e| e.to_string())?;
    session.album_id = Some(album_id.clone());
    persist_settings(&session, &app)?;

    Ok(album_id)
}

#[tauri::command]
async fn find_album_by_name(
    app: AppHandle,
    state: State<'_, Mutex<Session>>,
) -> Result<String, String> {
    let album_name = {
        let session = state.lock().map_err(|e| e.to_string())?;
        session.album_name.clone()
    };
    if album_name.trim().is_empty() {
        return Err("Album name is empty".to_string());
    }

    let album_id = find_album_api(&app, &album_name)
        .await?
        .ok_or_else(|| format!("No album named '{}' found", album_name))?;

    let mut session = state.lock().map_err(|e| e.to_string())?;
    session.album_id = Some(album_id.clone());
    persist_settings(&session, &app)?;

    Ok(album_id)
}

/// Sets the target album during first-run setup, reusing an existing album of
/// that name or creating it, so a scan can start right after sign-in.
#[tauri::command]
async fn setup_album(
    app: AppHandle,
    state: State<'_, Mutex<Session>>,
    album_name: String,
) -> Result<String, String> {
    let album_name = album_name.trim().to_string();
    if album_name.is_empty() {
        return Err("Album name is empty".to_string());
    }

    let album_id = resolve_album(&app, &album_name).await?;

    let mut session = state.lock().map_err(|e| e.to_string())?;
    session.album_name = album_name;
    session.album_id = Some(album_id.clone());
    persist_settings(&session, &app)?;

    Ok(album_id)
}

// ---------- Upload ----------

fn system_time_to_rfc3339(time: std::time::SystemTime) -> Option<String> {
    let d = time.duration_since(std::time::SystemTime::UNIX_EPOCH).ok()?;
    chrono::DateTime::<chrono::Utc>::from_timestamp(d.as_secs() as i64, d.subsec_nanos())
        .map(|dt| dt.to_rfc3339())
}

fn asset_metadata(path: &str) -> Result<(String, String, String), String> {
    let meta = fs::metadata(path).map_err(|e| e.to_string())?;
    let file_name = Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("image")
        .to_string();

    let modified = meta.modified().ok();
    let modified_secs = modified
        .and_then(|t| t.duration_since(std::time::SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let modified_at = modified
        .and_then(system_time_to_rfc3339)
        .unwrap_or_default();
    // Not all filesystems expose birth time; fall back to mtime for fileCreatedAt.
    let created_at = meta
        .created()
        .ok()
        .and_then(system_time_to_rfc3339)
        .unwrap_or_else(|| modified_at.clone());

    let device_asset_id = format!("{}-{}-{}", file_name, meta.len(), modified_secs);

    Ok((created_at, modified_at, device_asset_id))
}

async fn upload_asset_form(image_path: &str) -> Result<reqwest::multipart::Form, String> {
    let (created_at, modified_at, device_asset_id) = asset_metadata(image_path)?;
    let part = reqwest::multipart::Part::file(image_path)
        .await
        .map_err(|e| e.to_string())?;
    Ok(reqwest::multipart::Form::new()
        .part("assetData", part)
        .text("deviceAssetId", device_asset_id)
        .text("deviceId", "symmich-desktop")
        .text("assetType", "IMAGE")
        .text("fileCreatedAt", created_at)
        .text("fileModifiedAt", modified_at))
}

async fn upload_asset(app: &AppHandle, image_path: &str) -> Result<reqwest::Response, String> {
    let client = reqwest::Client::new();
    let upload_url = format!("{}/api/assets", server_url(app));

    for _ in 0..2 {
        let token = valid_token(app).await?;
        let form = upload_asset_form(image_path).await?;
        let response = client
            .post(&upload_url)
            .bearer_auth(&token)
            .multipart(form)
            .send()
            .await
            .map_err(|e| e.to_string())?;

        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            relogin(app).await?;
            continue;
        }

        return Ok(response);
    }

    Err("Unauthorized".to_string())
}

async fn upload_image(app: &AppHandle, album_id: &str, image_path: &str) -> Result<(), String> {
    let file_name = Path::new(image_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("image")
        .to_string();

    let response = upload_asset(app, image_path).await.map_err(|e| explain_send_error(&e))?;
    let status = response.status();
    let body = response.bytes().await.map_err(|e| explain_send_error(&e.to_string()))?;
    let parsed: serde_json::Value =
        serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);

    if !status.is_success() {
        return Err(explain_upload_status(status, &parsed));
    }

    let asset_id = parsed
        .get("id")
        .and_then(|i| i.as_str())
        .ok_or_else(|| format!("No asset id returned for {}", file_name))?
        .to_string();

    let add_body = serde_json::json!({ "ids": [asset_id] });
    let (add_status, add_parsed) = api_json_request(
        app,
        reqwest::Method::PUT,
        &format!("/api/albums/{}/assets", album_id),
        Some(add_body),
    )
    .await?;

    if !add_status.is_success() {
        return Err(format!(
            "Uploaded, but Immich wouldn't add it to the album ({}): {}",
            add_status,
            server_message(&add_parsed)
        ));
    }

    Ok(())
}

/// The `message` Immich puts in error responses, or the whole body.
fn server_message(parsed: &serde_json::Value) -> String {
    match parsed.get("message") {
        Some(serde_json::Value::String(m)) => m.clone(),
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .filter_map(|i| i.as_str())
            .collect::<Vec<_>>()
            .join("; "),
        _ if parsed.is_null() => "no details".to_string(),
        _ => parsed.to_string(),
    }
}

fn explain_upload_status(status: reqwest::StatusCode, parsed: &serde_json::Value) -> String {
    let detail = server_message(parsed);
    let lower = detail.to_lowercase();
    let why = match status.as_u16() {
        _ if lower.contains("unsupported") || lower.contains("file type") => {
            "Immich doesn't accept this kind of file".to_string()
        }
        413 => "The file is too big for the server (or the proxy in front of it)".to_string(),
        401 | 403 => "The server refused the upload (check the account's permissions or storage quota)".to_string(),
        507 => "The server is out of storage space".to_string(),
        500..=599 => "The server had an error while saving it".to_string(),
        _ => "The server rejected it".to_string(),
    };
    format!("{} ({} {})", why, status.as_u16(), detail)
}

fn explain_send_error(err: &str) -> String {
    let lower = err.to_lowercase();
    if lower.contains("no such file") || (lower.contains("not found") && lower.contains("os error")) {
        format!("The file was moved or deleted during the scan ({})", err)
    } else if lower.contains("permission denied") || lower.contains("access is denied") {
        format!("Symmich isn't allowed to read this file ({})", err)
    } else if lower.contains("timed out") || lower.contains("timeout") {
        format!("The upload timed out; it will be retried next scan ({})", err)
    } else if lower.contains("connect") || lower.contains("dns") || lower.contains("error sending request") {
        format!("Couldn't reach the server; it will be retried next scan ({})", err)
    } else {
        err.to_string()
    }
}

/// Asks Immich what it would do with each file (by checksum) without
/// uploading it, to explain why a file still isn't in the album.
/// Returns full path -> reason for the files Immich has an answer about.
async fn explain_with_server(app: &AppHandle, files: &[(String, String)]) -> HashMap<String, String> {
    let mut reasons = HashMap::new();
    for chunk in files.chunks(500) {
        let assets: Vec<serde_json::Value> = chunk
            .iter()
            .map(|(path, checksum)| serde_json::json!({ "id": path, "checksum": checksum }))
            .collect();
        let Ok((status, parsed)) = api_json_request(
            app,
            reqwest::Method::POST,
            "/api/assets/bulk-upload-check",
            Some(serde_json::json!({ "assets": assets })),
        )
        .await
        else {
            continue;
        };
        if !status.is_success() {
            continue;
        }
        let Some(results) = parsed.get("results").and_then(|r| r.as_array()) else {
            continue;
        };
        for result in results {
            let Some(path) = result.get("id").and_then(|i| i.as_str()) else {
                continue;
            };
            let action = result.get("action").and_then(|a| a.as_str()).unwrap_or("");
            let reason = result.get("reason").and_then(|r| r.as_str()).unwrap_or("");
            let trashed = result.get("isTrashed").and_then(|t| t.as_bool()).unwrap_or(false);
            let text = match (action, reason) {
                ("reject", "duplicate") if trashed => {
                    "Immich already has this photo, but it's in Immich's trash. Restore it from the trash in Immich and it will show up in the album."
                }
                ("reject", "duplicate") => {
                    "Immich already has this photo, but it doesn't show in this album. It's probably archived, hidden, or in the locked folder in Immich."
                }
                ("reject", "unsupported-format") => "Immich doesn't support this kind of file, so it can't be uploaded.",
                _ => continue,
            };
            reasons.insert(path.to_string(), text.to_string());
        }
    }
    reasons
}

// ---------- Pull / two-way sync ----------

fn ext_from_asset(asset: &serde_json::Value) -> String {
    if let Some(name) = asset.get("originalFileName").and_then(|n| n.as_str()) {
        if let Some(ext) = Path::new(name).extension().and_then(|e| e.to_str()) {
            let ext = ext.to_lowercase();
            if IMAGE_EXTENSIONS.contains(&ext.as_str()) {
                return format!(".{}", ext);
            }
        }
    }
    match asset.get("mimeType").and_then(|m| m.as_str()) {
        Some("image/png") => ".png".to_string(),
        Some("image/webp") => ".webp".to_string(),
        Some("image/gif") => ".gif".to_string(),
        Some("image/heic") => ".heic".to_string(),
        Some("image/heif") => ".heif".to_string(),
        _ => ".jpg".to_string(),
    }
}

/// Streams an asset's original into `target`. The download goes to a hidden
/// temp file first so an interrupted transfer never leaves a half-written
/// photo, and a symlink at `target` is replaced rather than written through.
async fn download_asset_to(app: &AppHandle, asset_id: &str, target: &Path) -> Result<(), String> {
    use std::io::Write;

    if !valid_asset_id(asset_id) {
        return Err(format!("Refusing asset with an unexpected id '{}'", asset_id));
    }
    let client = reqwest::Client::new();
    let url = format!("{}/api/assets/{}/original", server_url(app), asset_id);

    let mut response = None;
    for _ in 0..2 {
        let token = valid_token(app).await?;
        let r = client.get(&url).bearer_auth(&token).send().await.map_err(|e| e.to_string())?;
        if r.status() == reqwest::StatusCode::UNAUTHORIZED {
            relogin(app).await?;
            continue;
        }
        response = Some(r);
        break;
    }
    let mut response = response.ok_or_else(|| "Unauthorized".to_string())?;
    if !response.status().is_success() {
        return Err(format!("Download failed with status {}", response.status()));
    }

    let dir = target.parent().ok_or_else(|| "Invalid download path".to_string())?;
    let tmp = dir.join(format!(".symmich-{}.part", asset_id));
    let result = async {
        let mut file = fs::File::create(&tmp).map_err(|e| e.to_string())?;
        while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
            file.write_all(&chunk).map_err(|e| e.to_string())?;
        }
        file.sync_all().map_err(|e| e.to_string())?;
        drop(file);
        // replace what's there (Windows can't rename over an existing file)
        if fs::symlink_metadata(target).is_ok() {
            fs::remove_file(target).map_err(|e| e.to_string())?;
        }
        fs::rename(&tmp, target).map_err(|e| e.to_string())
    }
    .await;
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[tauri::command]
async fn pull_album(app: AppHandle) -> Result<PullResult, String> {
    let (album_id, local_folder, depth) = {
        let state = app.state::<Mutex<Session>>();
        let session = state.lock().map_err(|e| e.to_string())?;
        (session.album_id.clone(), session.local_folder.clone(), session.scan_depth)
    };

    let album_id = album_id.ok_or_else(|| "No album selected. Create or find an album first.".to_string())?;
    if local_folder.trim().is_empty() {
        return Err("No local folder set. Add one in Settings.".to_string());
    }
    fs::create_dir_all(&local_folder).map_err(|e| e.to_string())?;

    let assets = fetch_album_assets(&app, &album_id).await?;

    // Anything already on disk (e.g. files this app uploaded, possibly in
    // subfolders) is matched by content so it isn't downloaded a second time.
    let mut local_checksums = std::collections::HashSet::new();
    for file in scan_all_images(&local_folder, depth)? {
        local_checksums.insert(file_sha1_hex(&file)?);
    }

    let mut manifest = Manifest::load(&local_folder);
    let mut downloaded = 0;
    let mut skipped = 0;
    let total = assets.len();

    for asset in &assets {
        let asset_id = asset.get("id").and_then(|i| i.as_str()).unwrap_or("");
        let checksum = asset_checksum_hex(asset);
        let present = checksum.as_ref().is_some_and(|c| local_checksums.contains(c));
        // Only well-formed ids are trusted: the id can end up in the file name.
        if !valid_asset_id(asset_id) || manifest.contains_asset(asset_id) || present {
            skipped += 1;
            continue;
        }

        // The server's file name is used only if it is a plain image file name;
        // otherwise the file is named after its id.
        let file_name = asset
            .get("originalFileName")
            .and_then(|n| n.as_str())
            .and_then(safe_image_file_name)
            .unwrap_or_else(|| format!("{}{}", asset_id, ext_from_asset(asset)));
        if safe_image_file_name(&file_name).is_none() {
            skipped += 1;
            continue;
        }
        let target = Path::new(&local_folder).join(&file_name);
        // A different file with the same name (or a link there) is a conflict;
        // leave it for conflict resolution rather than overwriting it.
        if fs::symlink_metadata(&target).is_ok() {
            skipped += 1;
            continue;
        }

        download_asset_to(&app, asset_id, &target).await?;
        if let Some(c) = checksum {
            local_checksums.insert(c);
        }

        manifest.assets.push(PulledAsset {
            asset_id: asset_id.to_string(),
            file_name: file_name.clone(),
        });
        downloaded += 1;

        let _ = app.emit(
            "scan-progress",
            serde_json::json!({ "current": downloaded, "total": total, "file": file_name }),
        );
    }

    manifest.save(&local_folder)?;

    let result = PullResult {
        downloaded,
        skipped,
        total,
    };
    let _ = app.emit("pull-status", &result);
    Ok(result)
}

// ---------- Local <-> Remote diff & conflict resolution ----------

#[tauri::command]
async fn sync_diff(app: AppHandle) -> Result<SyncDiff, String> {
    let (album_id, local_folder, depth) = {
        let state = app.state::<Mutex<Session>>();
        let session = state.lock().map_err(|e| e.to_string())?;
        (session.album_id.clone(), session.local_folder.clone(), session.scan_depth)
    };

    let album_id = album_id.ok_or_else(|| "No album selected. Create or find an album first.".to_string())?;
    if local_folder.trim().is_empty() {
        return Err("No local folder set. Add one in Settings.".to_string());
    }

    let assets = fetch_album_assets(&app, &album_id).await?;

    let mut remote_by_checksum: HashMap<String, &serde_json::Value> = HashMap::new();
    let mut remote_name_to_checksum: HashMap<String, String> = HashMap::new();
    for asset in &assets {
        if let Some(checksum) = asset_checksum_hex(asset) {
            remote_by_checksum.insert(checksum.clone(), asset);
            if let Some(name) = asset.get("originalFileName").and_then(|n| n.as_str()) {
                if let Some(base) = Path::new(name).file_name().and_then(|f| f.to_str()) {
                    remote_name_to_checksum.insert(base.to_string(), checksum);
                }
            }
        }
    }

    let local_files = scan_all_images(&local_folder, depth)?;
    let mut local_only_checksums: Vec<(String, String)> = Vec::new();
    let mut synced = Vec::new();
    let mut local_only = Vec::new();
    let mut conflicts = Vec::new();
    let mut matched_remote = std::collections::HashSet::new();

    for file in &local_files {
        let local_checksum = file_sha1_hex(file)?;
        let rel_path = relative_to(&local_folder, file);
        let file_name = Path::new(file)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();

        if remote_by_checksum.contains_key(&local_checksum) {
            matched_remote.insert(local_checksum);
            synced.push(rel_path);
            continue;
        }

        if let Some(remote_checksum) = remote_name_to_checksum.get(&file_name) {
            if *remote_checksum != local_checksum {
                conflicts.push(Conflict {
                    file: rel_path,
                    local_checksum,
                    remote_checksum: remote_checksum.clone(),
                });
                continue;
            }
        }

        local_only_checksums.push((file.clone(), local_checksum));
        local_only.push(rel_path);
    }

    let failures = {
        let state = app.state::<Mutex<Session>>();
        let session = state.lock().map_err(|e| e.to_string())?;
        session.upload_failures.clone()
    };
    let server_reasons = explain_with_server(&app, &local_only_checksums).await;
    let mut not_synced: Vec<NotSynced> = conflicts
        .iter()
        .map(|c| NotSynced {
            file: c.file.clone(),
            reason: "A different photo with the same name is already in the album. Pick which one to keep under Conflicts.".to_string(),
        })
        .collect();
    for (path, _) in &local_only_checksums {
        let reason = server_reasons
            .get(path)
            .or_else(|| failures.get(path))
            .cloned()
            .unwrap_or_else(|| "Not uploaded yet. It will go up on the next scan.".to_string());
        not_synced.push(NotSynced {
            file: relative_to(&local_folder, path),
            reason,
        });
    }

    let mut remote_only = Vec::new();
    for asset in &assets {
        let Some(checksum) = asset_checksum_hex(asset) else {
            continue;
        };
        if matched_remote.contains(&checksum) {
            continue;
        }
        if let Some(name) = asset.get("originalFileName").and_then(|n| n.as_str()) {
            if let Some(base) = Path::new(name).file_name().and_then(|f| f.to_str()) {
                remote_only.push(base.to_string());
                continue;
            }
        }
        if let Some(id) = asset.get("id").and_then(|i| i.as_str()) {
            remote_only.push(format!("{}{}", id, ext_from_asset(asset)));
        }
    }

    Ok(SyncDiff {
        local_count: local_files.len(),
        remote_count: assets.len(),
        local_only,
        remote_only,
        synced,
        conflicts,
        not_synced,
    })
}

#[tauri::command]
async fn resolve_conflict(
    app: AppHandle,
    file: String,
    keep: String,
) -> Result<ResolveResult, String> {
    let album_id = {
        let state = app.state::<Mutex<Session>>();
        let session = state.lock().map_err(|e| e.to_string())?;
        session.album_id.clone()
    };
    let album_id = album_id.ok_or_else(|| "No album selected. Create or find an album first.".to_string())?;

    let assets = fetch_album_assets(&app, &album_id).await?;

    // `file` is relative to the sync folder; remote assets are matched by base name.
    if Path::new(&file)
        .components()
        .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return Err(format!("Invalid file path '{}'", file));
    }
    let base_name = Path::new(&file)
        .file_name()
        .and_then(|f| f.to_str())
        .unwrap_or(&file)
        .to_string();
    let asset = assets
        .iter()
        .find(|a| {
            a.get("originalFileName")
                .and_then(|n| n.as_str())
                .map(|n| Path::new(n).file_name().and_then(|f| f.to_str()).unwrap_or(n) == base_name)
                .unwrap_or(false)
        })
        .ok_or_else(|| format!("No remote asset named '{}' found", base_name))?;

    let asset_id = asset
        .get("id")
        .and_then(|i| i.as_str())
        .filter(|id| valid_asset_id(id))
        .ok_or_else(|| "Missing or invalid asset id".to_string())?;

    let local_folder = {
        let state = app.state::<Mutex<Session>>();
        let session = state.lock().map_err(|e| e.to_string())?;
        session.local_folder.clone()
    };

    if keep == "remote" {
        if local_folder.trim().is_empty() {
            return Err("No local folder set. Add one in Settings.".to_string());
        }
        let target = Path::new(&local_folder).join(&file);
        // Don't follow a link out of the sync folder: the parent folders must
        // be real folders inside it.
        let root = fs::canonicalize(&local_folder).map_err(|e| e.to_string())?;
        let parent = target.parent().ok_or_else(|| "Invalid file path".to_string())?;
        let real_parent = fs::canonicalize(parent).map_err(|e| e.to_string())?;
        if !real_parent.starts_with(&root) {
            return Err(format!("'{}' is outside the sync folder", file));
        }
        download_asset_to(&app, asset_id, &target).await?;
        Ok(ResolveResult {
            action: "remote".to_string(),
            file,
        })
    } else {
        let body = serde_json::json!({ "ids": [asset_id] });
        let (status, parsed) = api_json_request(
            &app,
            reqwest::Method::DELETE,
            &format!("/api/albums/{}/assets", album_id),
            Some(body),
        )
        .await?;
        if !status.is_success() {
            return Err(format!(
                "Removing asset from album failed with status {}: {}",
                status, parsed
            ));
        }
        Ok(ResolveResult {
            action: "local".to_string(),
            file,
        })
    }
}

// ---------- Scan orchestration ----------

fn emit_status(app: &AppHandle, status: &ScanStatus) {
    let _ = app.emit("scan-status", status);
}

fn emit_progress(app: &AppHandle, current: usize, total: usize, file: &str) {
    let _ = app.emit(
        "scan-progress",
        serde_json::json!({ "current": current, "total": total, "file": file }),
    );
}

#[tauri::command]
async fn run_scan(app: AppHandle) -> Result<ScanResult, String> {
    run_scan_impl(&app).await
}

async fn run_scan_impl(app: &AppHandle) -> Result<ScanResult, String> {
    let snapshot = {
        let state = app.state::<Mutex<Session>>();
        let session = state.lock().map_err(|e| e.to_string())?;
        if session.scan_running {
            return Err("A scan is already running".to_string());
        }
        ScanSnapshot {
            album_name: session.album_name.clone(),
            album_id: session.album_id.clone(),
            local_folder: session.local_folder.clone(),
            scan_depth: session.scan_depth,
        }
    };

    if snapshot.local_folder.trim().is_empty() {
        return Err("No local folder set. Add one in Settings.".to_string());
    }

    {
        let state = app.state::<Mutex<Session>>();
        let mut session = state.lock().map_err(|e| e.to_string())?;
        session.scan_running = true;
        session.last_scan_error = None;
    }
    emit_status(
        app,
        &ScanStatus {
            running: true,
            ..Default::default()
        },
    );

    let outcome: Result<ScanResult, String> = async {
        let album_id = match snapshot.album_id {
            Some(id) if !id.is_empty() => id,
            _ => {
                let name = snapshot.album_name.trim().to_string();
                if name.is_empty() {
                    return Err("No album selected and album name is empty".to_string());
                }
                let id = resolve_album(app, &name).await?;
                let state = app.state::<Mutex<Session>>();
                let mut session = state.lock().map_err(|e| e.to_string())?;
                session.album_id = Some(id.clone());
                persist_settings(&session, app)?;
                id
            }
        };

        let images = images_pending_upload(app, &album_id, &snapshot.local_folder, snapshot.scan_depth).await?;
        let total = images.len();
        let mut uploaded = 0;
        let mut failures = HashMap::new();

        // Keep going past a file that fails, so one bad photo doesn't hold up
        // the rest; each failure's reason is shown in the app.
        for (index, image) in images.iter().enumerate() {
            match upload_image(app, &album_id, image).await {
                Ok(()) => uploaded += 1,
                Err(e) => {
                    tracing::warn!("upload failed for {}: {}", image, e);
                    failures.insert(image.clone(), e);
                }
            }
            emit_progress(app, index + 1, total, image);
        }

        let failed = failures.len();
        let state = app.state::<Mutex<Session>>();
        state.lock().map_err(|e| e.to_string())?.upload_failures = failures;
        Ok(ScanResult { uploaded, total, failed })
    }
    .await;

    let now = chrono::Utc::now().to_rfc3339();
    let (uploaded, total, failed, error) = match &outcome {
        Ok(result) => (result.uploaded, result.total, result.failed, None),
        Err(e) => (0, 0, 0, Some(e.clone())),
    };

    {
        let state = app.state::<Mutex<Session>>();
        let mut session = state.lock().map_err(|e| e.to_string())?;
        session.scan_running = false;
        session.last_scan = Some(now.clone());
        session.last_scan_count = uploaded;
        session.last_scan_total = total;
        session.last_scan_error = error.clone();
    }

    emit_status(
        app,
        &ScanStatus {
            running: false,
            last_run: Some(now),
            uploaded,
            total,
            failed,
            error: error.clone(),
        },
    );

    outcome
}

// ---------- File watcher + auto scan ----------

fn build_watcher(
    app: &AppHandle,
    folder: &str,
    depth: u32,
) -> Result<notify::RecommendedWatcher, String> {
    use notify::{Config, RecommendedWatcher, RecursiveMode, Watcher};

    let app = app.clone();
    let mut last_trigger = std::time::Instant::now();

    let mut watcher = RecommendedWatcher::new(
        move |result: Result<notify::Event, notify::Error>| {
            if let Ok(event) = result {
                let relevant = event.paths.iter().any(|p| is_image_path(p));
                if relevant && last_trigger.elapsed() >= Duration::from_secs(10) {
                    last_trigger = std::time::Instant::now();
                    let app = app.clone();
                    tauri::async_runtime::spawn(async move {
                        let _ = run_scan_impl(&app).await;
                    });
                }
            }
        },
        Config::default(),
    )
    .map_err(|e| e.to_string())?;

    watcher
        .watch(
            Path::new(folder),
            if depth > 0 {
                RecursiveMode::Recursive
            } else {
                RecursiveMode::NonRecursive
            },
        )
        .map_err(|e| e.to_string())?;

    Ok(watcher)
}

async fn auto_scan_loop(app: AppHandle) {
    let mut watcher: Option<notify::RecommendedWatcher> = None;
    let mut watched: Option<(String, u32)> = None;

    loop {
        let (folder, frequency, depth) = {
            let state = app.state::<Mutex<Session>>();
            let value = match state.lock() {
                Ok(session) => (
                    session.local_folder.clone(),
                    session.scan_frequency_minutes,
                    session.scan_depth,
                ),
                Err(_) => (String::new(), 0, 0),
            };
            value
        };

        let target = if folder.trim().is_empty() {
            None
        } else {
            Some((folder, depth))
        };

        if target != watched {
            watcher.take();
            watched = target.clone();
            if let Some((f, d)) = target {
                match build_watcher(&app, &f, d) {
                    Ok(w) => watcher = Some(w),
                    Err(e) => {
                        tracing::error!("failed to start file watcher: {}", e);
                        watched = None;
                    }
                }
            }
        }

        let delay = if frequency > 0 {
            frequency * 60
        } else {
            60
        };
        tokio::time::sleep(Duration::from_secs(delay)).await;

        if frequency > 0 {
            let _ = run_scan_impl(&app).await;
        }
    }
}

// ---------- Start at login ----------

#[tauri::command]
fn get_autostart(app: AppHandle) -> Result<bool, String> {
    use tauri_plugin_autostart::ManagerExt;
    app.autolaunch().is_enabled().map_err(|e| e.to_string())
}

#[tauri::command]
fn set_autostart(app: AppHandle, enabled: bool) -> Result<(), String> {
    use tauri_plugin_autostart::ManagerExt;
    let launcher = app.autolaunch();
    let result = if enabled { launcher.enable() } else { launcher.disable() };
    result.map_err(|e| format!("Couldn't change the start-up setting: {}", e))
}

/// Builds the main window from tauri.conf.json. It's created on demand rather
/// than at startup so the quiet launch at login can wait in the tray: on Linux
/// a window that was created hidden can't be shown again later.
fn create_main_window(app: &AppHandle, visible: bool) -> tauri::Result<()> {
    let Some(config) = app.config().app.windows.first().cloned() else {
        return Ok(());
    };
    let window = tauri::WebviewWindowBuilder::from_config(app, &config)?
        .visible(visible)
        .build()?;
    let app_handle = app.clone();
    window.on_window_event(move |event| {
        if let WindowEvent::CloseRequested { api, .. } = event {
            api.prevent_close();

            let close_behavior = {
                let state = app_handle.state::<Mutex<Session>>();
                state
                    .lock()
                    .map(|s| s.close_behavior.clone())
                    .unwrap_or_else(|_| default_close_behavior())
            };

            if close_behavior == "quit_confirm" {
                let exit_handle = app_handle.clone();
                app_handle
                    .dialog()
                    .message("Are you sure you want to quit Symmich?")
                    .title("Quit Symmich")
                    .kind(MessageDialogKind::Warning)
                    .buttons(MessageDialogButtons::OkCancel)
                    .show(move |confirmed| {
                        if confirmed {
                            exit_handle.exit(0);
                        }
                    });
            } else if let Some(window) = app_handle.get_webview_window("main") {
                let _ = window.hide();
            }
        }
    });
    Ok(())
}

fn show_main_window(app: &AppHandle) {
    match app.get_webview_window("main") {
        Some(window) => {
            let _ = window.show();
            let _ = window.unminimize();
            let _ = window.set_focus();
        }
        None => {
            if let Err(e) = create_main_window(app, true) {
                tracing::error!("failed to open the window: {}", e);
            }
        }
    }
}

// ---------- Tray icon ----------

/// GTK's native tray/menu widgets don't reliably follow the desktop's dark-mode
/// preference on their own (a known Tauri/muda issue on Linux, seen as a light
/// background with light — effectively invisible — text). Explicitly syncing
/// GTK's own dark-theme setting to whatever theme Tauri detected for the main
/// window keeps the tray menu's colors internally consistent.
#[cfg(target_os = "linux")]
fn sync_gtk_theme(is_dark: bool) {
    use gtk::prelude::GtkSettingsExt;
    if let Some(settings) = gtk::Settings::default() {
        settings.set_gtk_application_prefer_dark_theme(is_dark);
    }
}

#[cfg(not(target_os = "linux"))]
fn sync_gtk_theme(_is_dark: bool) {}

fn setup_tray(app: &mut tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    let show = MenuItem::with_id(app, "show", "Show Symmich", true, None::<&str>)?;
    let scan = MenuItem::with_id(app, "scan", "Scan now", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &scan, &quit])?;

    // Transparent-background logo reads better in panels than the boxed app icon.
    let icon = tauri::include_image!("icons/tray.png");

    TrayIconBuilder::with_id("main-tray")
        .icon(icon)
        .tooltip("Symmich")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| {
            match event.id.as_ref() {
                "show" => show_main_window(app),
                "scan" => {
                    let app = app.clone();
                    tauri::async_runtime::spawn(async move {
                        let _ = run_scan_impl(&app).await;
                    });
                }
                "quit" => app.exit(0),
                _ => {}
            }
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        })
        .build(app)?;

    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(
            tauri_plugin_autostart::Builder::new()
                .args([AUTOSTART_ARG])
                .build(),
        )
        .setup(|app| {
            let session = Session::load(app.handle());
            app.manage(Mutex::new(session));

            // The quiet launch at login waits in the tray without a window.
            if !std::env::args().any(|a| a == AUTOSTART_ARG) {
                create_main_window(app.handle(), true)?;
            }

            let prefers_dark = app
                .get_webview_window("main")
                .and_then(|w| w.theme().ok())
                .map(|theme| matches!(theme, tauri::Theme::Dark))
                .unwrap_or(false);
            sync_gtk_theme(prefers_dark);

            if let Err(e) = setup_tray(app) {
                tracing::error!("failed to create tray icon: {}", e);
            }

            let app_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                auto_scan_loop(app_handle).await;
            });

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            login,
            logout,
            get_session,
            get_settings,
            save_settings,
            get_autostart,
            set_autostart,
            get_scan_status,
            find_images,
            create_album,
            find_album_by_name,
            setup_album,
            run_scan,
            pull_album,
            sync_diff,
            resolve_conflict
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_depth_limits_subfolders() {
        let root = std::env::temp_dir().join(format!("symmich-scan-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::create_dir_all(root.join(".hidden")).unwrap();
        for f in ["top.jpg", "a/one.png", "a/b/two.jpg", ".hidden/skip.jpg", "notes.txt"] {
            fs::write(root.join(f), b"x").unwrap();
        }
        let folder = root.to_str().unwrap();
        let names = |depth| -> Vec<String> {
            scan_all_images(folder, depth)
                .unwrap()
                .iter()
                .map(|p| relative_to(folder, p))
                .collect()
        };

        assert_eq!(names(0), vec!["top.jpg"]);
        assert_eq!(names(1), vec!["a/one.png", "top.jpg"]);
        assert_eq!(names(5), vec!["a/b/two.jpg", "a/one.png", "top.jpg"]);

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn server_url_must_be_https_off_the_home_network() {
        assert_eq!(normalize_server_url("https://immich.example.com/").unwrap(), "https://immich.example.com");
        assert_eq!(normalize_server_url(" https://photos.example.com/immich ").unwrap(), "https://photos.example.com/immich");
        assert!(normalize_server_url("http://immich.example.com").is_err());
        assert!(normalize_server_url("immich.example.com").is_err());
        assert!(normalize_server_url("ftp://immich.example.com").is_err());
        assert!(normalize_server_url("https://user:pw@immich.example.com").is_err());
        assert!(normalize_server_url("").is_err());
        for local in [
            "http://192.168.1.20:2283",
            "http://10.0.0.5:2283",
            "http://localhost:2283",
            "http://127.0.0.1:2283",
            "http://immich.local:2283",
            "http://nas:2283",
            "http://[fd00::5]:2283",
        ] {
            assert!(normalize_server_url(local).is_ok(), "{} should be allowed", local);
        }
        assert!(normalize_server_url("http://8.8.8.8:2283").is_err());
    }

    #[test]
    fn server_ids_and_names_cannot_escape_the_sync_folder() {
        assert!(valid_asset_id("3f2b8c1e-9a4d-4e7b-8c2a-1d5e6f7a8b9c"));
        assert!(!valid_asset_id("../../etc/passwd"));
        assert!(!valid_asset_id("3f2b8c1e-9a4d-4e7b-8c2a-1d5e6f7a8b9/"));
        assert!(!valid_asset_id(""));

        assert_eq!(safe_image_file_name("IMG_0001.JPG").as_deref(), Some("IMG_0001.JPG"));
        assert_eq!(safe_image_file_name("../../evil.jpg").as_deref(), Some("evil.jpg"));
        assert_eq!(safe_image_file_name("..\\..\\evil.jpg").as_deref(), Some("evil.jpg"));
        assert_eq!(safe_image_file_name("dir/photo.png").as_deref(), Some("photo.png"));
        assert!(safe_image_file_name("run.desktop").is_none());
        assert!(safe_image_file_name("script.bat").is_none());
        assert!(safe_image_file_name(".bashrc").is_none());
        assert!(safe_image_file_name("..").is_none());
        assert!(safe_image_file_name("photo.jpg:stream").is_none());
        assert!(safe_image_file_name("a\u{0}b.jpg").is_none());
    }
}
