//! Pure-Rust version checker, GitHub Release downloader (via native Windows WinHTTP TLS),
//! SHA-256 verifier, ZIP extractor, and atomic live-binary hot-swapper for `agy-computer-use`.

use agy_protocol::GUIDES;
use flate2::read::DeflateDecoder;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::env;
use std::ffi::c_void;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};
use url::Url;
use windows::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WinHttpSetTimeouts, WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, WINHTTP_FLAG_SECURE,
    WINHTTP_OPEN_REQUEST_FLAGS, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
};
use windows_core::PCWSTR;

pub const DEFAULT_GITHUB_REPO: &str = "Ducnguyen141224/agy-computer-use";
pub const DEFAULT_RELEASE_API_URL: &str =
    "https://api.github.com/repos/Ducnguyen141224/agy-computer-use/releases/latest";
pub const RELEASE_ZIP_ASSET_NAME: &str = "agy-computer-use-windows-x64.zip";
pub const RELEASE_SHA256_ASSET_NAME: &str = "agy-computer-use-windows-x64.zip.sha256";
pub const RELEASE_SETUP_EXE_ASSET_NAME: &str = "AGY-Computer-Use-Setup-x64.exe";
const UPDATE_CACHE_TTL_MS: u64 = 2 * 60 * 60 * 1000; // 2 hours
const AUTO_UPDATE_LOCK_STALE_MS: u64 = 5 * 60 * 1000; // 5 minutes
const MAX_SINGLE_FILE_BYTES: usize = 160 * 1024 * 1024; // 160 MiB cap per file
const MAX_TOTAL_UNZIP_BYTES: usize = 320 * 1024 * 1024; // 320 MiB cap per archive

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Option<String>,
}

impl SemVer {
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim().trim_start_matches(['v', 'V']);
        if trimmed.is_empty() {
            return None;
        }
        let without_build = trimmed.split('+').next().unwrap_or(trimmed);
        let (core, pre) = match without_build.split_once('-') {
            Some((c, p)) if !p.is_empty() => (c, Some(p.to_string())),
            Some((c, _)) => (c, None),
            None => (without_build, None),
        };
        let mut parts = core.split('.');
        let major = parts.next()?.parse::<u64>().ok()?;
        let minor = parts.next().unwrap_or("0").parse::<u64>().ok()?;
        let patch = parts.next().unwrap_or("0").parse::<u64>().ok()?;
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            major,
            minor,
            patch,
            pre,
        })
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        match self
            .major
            .cmp(&other.major)
            .then_with(|| self.minor.cmp(&other.minor))
            .then_with(|| self.patch.cmp(&other.patch))
        {
            Ordering::Equal => match (&self.pre, &other.pre) {
                (None, None) => Ordering::Equal,
                // Stable release > pre-release (SemVer 2.0.0 §11)
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => a.cmp(b),
            },
            non_eq => non_eq,
        }
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseCheckInfo {
    pub current_version: String,
    pub latest_version: String,
    pub tag_name: String,
    pub update_available: bool,
    pub release_url: String,
    pub zip_url: Option<String>,
    pub sha256_url: Option<String>,
    pub published_at: Option<String>,
    pub checked_at_epoch_ms: u64,
    #[serde(default)]
    pub auto_updated_to: Option<String>,
}

impl ReleaseCheckInfo {
    pub fn to_status_json(&self) -> Value {
        let exe_hint = env::current_exe()
            .map(|p| format!("\"{}\" --update", p.display()))
            .unwrap_or_else(|_| "agy-computer-use --update".to_string());
        json!({
            "current_version": self.current_version,
            "latest_version": self.latest_version,
            "tag_name": self.tag_name,
            "update_available": self.update_available,
            "auto_update_enabled": is_silent_auto_update_enabled(),
            "auto_updated_ready_on_reload": self.auto_updated_to,
            "release_url": self.release_url,
            "checked_at_epoch_ms": self.checked_at_epoch_ms,
            "update_command": exe_hint,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdaterSettings {
    #[serde(default = "default_true")]
    pub auto_update: bool,
}

fn default_true() -> bool {
    true
}

impl Default for UpdaterSettings {
    fn default() -> Self {
        Self { auto_update: true }
    }
}

pub fn updater_settings_path() -> PathBuf {
    agy_local_app_data_dir().join("settings.json")
}

pub fn read_updater_settings() -> UpdaterSettings {
    fs::read_to_string(updater_settings_path())
        .ok()
        .and_then(|s| serde_json::from_str::<UpdaterSettings>(&s).ok())
        .unwrap_or_default()
}

pub fn write_updater_settings(settings: &UpdaterSettings) -> Result<(), String> {
    let path = updater_settings_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed creating '{}': {e}", parent.display()))?;
    }
    let pretty = serde_json::to_string_pretty(settings)
        .map_err(|e| format!("Serialize settings failed: {e}"))?;
    fs::write(&path, format!("{pretty}\n"))
        .map_err(|e| format!("Failed writing '{}': {e}", path.display()))
}

pub fn is_silent_auto_update_enabled() -> bool {
    if let Ok(v) = env::var("AGY_AUTO_UPDATE") {
        let t = v.trim();
        if matches!(t, "0" | "false" | "FALSE" | "no" | "off") {
            return false;
        }
        if matches!(t, "1" | "true" | "TRUE" | "yes" | "on") {
            return true;
        }
    }
    read_updater_settings().auto_update
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn agy_local_app_data_dir() -> PathBuf {
    if let Ok(custom) = env::var("AGY_LOCAL_APPDATA_DIR") {
        if !custom.trim().is_empty() {
            return PathBuf::from(custom);
        }
    }
    if let Ok(local) = env::var("LOCALAPPDATA") {
        if !local.trim().is_empty() {
            return PathBuf::from(local).join("agy-computer-use");
        }
    }
    if let Ok(profile) = env::var("USERPROFILE") {
        if !profile.trim().is_empty() {
            return PathBuf::from(profile)
                .join("AppData")
                .join("Local")
                .join("agy-computer-use");
        }
    }
    env::temp_dir().join("agy-computer-use")
}

pub fn update_cache_path() -> PathBuf {
    agy_local_app_data_dir().join("update-check.json")
}

pub fn read_cached_update_info() -> Option<ReleaseCheckInfo> {
    let raw = fs::read_to_string(update_cache_path()).ok()?;
    let mut info: ReleaseCheckInfo = serde_json::from_str(&raw).ok()?;
    let current = env!("CARGO_PKG_VERSION").to_string();
    info.current_version = current.clone();
    if let (Some(cur_sv), Some(lat_sv)) = (
        SemVer::parse(&current),
        SemVer::parse(&info.latest_version),
    ) {
        info.update_available = lat_sv > cur_sv;
        if !info.update_available {
            info.auto_updated_to = None;
        }
    } else {
        info.update_available = false;
    }
    Some(info)
}

fn write_cached_update_info(info: &ReleaseCheckInfo) {
    let path = update_cache_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(pretty) = serde_json::to_string_pretty(info) {
        let _ = fs::write(path, format!("{pretty}\n"));
    }
}

struct AutoUpdateLockGuard(PathBuf);

impl Drop for AutoUpdateLockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn acquire_auto_update_lock() -> Option<AutoUpdateLockGuard> {
    let dir = agy_local_app_data_dir();
    let _ = fs::create_dir_all(&dir);
    let lock_path = dir.join("auto-update.lock");
    if let Ok(raw) = fs::read_to_string(&lock_path) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            let ts = v.get("ts").and_then(Value::as_u64).unwrap_or(0);
            if now_epoch_ms().saturating_sub(ts) > AUTO_UPDATE_LOCK_STALE_MS {
                let _ = fs::remove_file(&lock_path);
            }
        }
    }
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock_path)
        .ok()?;
    let _ = std::io::Write::write_all(
        &mut file,
        serde_json::to_string(&json!({
            "pid": std::process::id(),
            "ts": now_epoch_ms(),
        }))
        .unwrap_or_default()
        .as_bytes(),
    );
    Some(AutoUpdateLockGuard(lock_path))
}

/// Checks GitHub Releases and silently applies any newer release in the background when
/// `auto_update` is enabled (like Chrome / VS Code). Never interrupts the active MCP session.
pub fn run_silent_auto_update_once(
    api_url_override: Option<&str>,
    install_dir_override: Option<&Path>,
    plugin_dir_override: Option<&Path>,
    mcp_config_override: Option<&Path>,
    skip_extension_setup: bool,
) -> Result<Option<Value>, String> {
    let info = check_latest_release(api_url_override, 8_000)?;
    if !info.update_available || !is_silent_auto_update_enabled() {
        return Ok(None);
    }
    if info.zip_url.is_none() {
        return Ok(None);
    }

    // Protect uncommitted Rust source edits in a developer workspace from silent binary overwrite
    if install_dir_override.is_none() {
        if let Ok(layout) = detect_install_layout(None) {
            if layout.is_cargo_repo {
                let dirty_crates = Command::new("git")
                    .args([
                        "-C",
                        &layout.root_dir.to_string_lossy(),
                        "status",
                        "--porcelain",
                        "--",
                        "crates",
                    ])
                    .output()
                    .map(|o| o.status.success() && !o.stdout.is_empty())
                    .unwrap_or(false);
                if dirty_crates {
                    return Ok(None);
                }
            }
        }
    }

    let Some(_lock) = acquire_auto_update_lock() else {
        return Ok(None);
    };

    let opts = UpdateOptions {
        check_only: false,
        force: false,
        skip_checksum: false,
        install_dir: install_dir_override.map(Path::to_path_buf),
        api_url: api_url_override.map(str::to_string),
        json_output: true,
        plugin_dir_override: plugin_dir_override.map(Path::to_path_buf),
        mcp_config_override: mcp_config_override.map(Path::to_path_buf),
        skip_extension_setup,
    };
    let res = execute_update(&opts)?;
    let mut staged_cache = info.clone();
    staged_cache.auto_updated_to = Some(info.latest_version.clone());
    write_cached_update_info(&staged_cache);
    Ok(Some(res))
}

/// Spawns a non-blocking background auto-updater (throttled to once every 2 hours).
/// Completely disabled when `AGY_NO_UPDATE_CHECK` is set to `"1"` or `"true"`.
pub fn spawn_background_update_check() {
    if env::var("AGY_NO_UPDATE_CHECK")
        .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"))
        .unwrap_or(false)
    {
        return;
    }
    if let Some(cached) = read_cached_update_info() {
        let age = now_epoch_ms().saturating_sub(cached.checked_at_epoch_ms);
        if age < UPDATE_CACHE_TTL_MS && (!cached.update_available || cached.auto_updated_to.is_some()) {
            return;
        }
    }
    let _ = std::thread::Builder::new()
        .name("agy-silent-auto-updater".to_string())
        .spawn(|| {
            // Delay 3s so MCP initialize and tools/list experience zero startup contention
            std::thread::sleep(std::time::Duration::from_secs(3));
            let _ = run_silent_auto_update_once(None, None, None, None, false);
        });
}

struct WinHttpHandle(*mut c_void);

impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Valid WinHTTP HINTERNET handle owned exclusively by this wrapper.
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Performs an HTTP(S) GET request via Windows native WinHTTP (Schannel TLS 1.2/1.3 + automatic redirects).
/// Remote hosts strictly require `https://`; plain `http://` is permitted only for `127.0.0.1` / `localhost` tests.
pub fn winhttp_get_bytes(raw_url: &str, timeout_ms: i32, max_bytes: usize) -> Result<Vec<u8>, String> {
    let parsed = Url::parse(raw_url).map_err(|e| format!("Invalid URL '{raw_url}': {e}"))?;
    let scheme = parsed.scheme();
    let host = parsed
        .host_str()
        .ok_or_else(|| format!("URL '{raw_url}' is missing a host"))?;
    let is_loopback = matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]");
    let is_https = match scheme {
        "https" => true,
        "http" if is_loopback => false,
        "http" => {
            return Err(format!(
                "Refusing insecure HTTP update URL for non-loopback host '{host}'"
            ))
        }
        other => return Err(format!("Unsupported URL scheme '{other}'")),
    };
    let port = parsed
        .port_or_known_default()
        .unwrap_or(if is_https { 443 } else { 80 });

    let mut path_and_query = parsed.path().to_string();
    if path_and_query.is_empty() {
        path_and_query.push('/');
    }
    if let Some(q) = parsed.query() {
        path_and_query.push('?');
        path_and_query.push_str(q);
    }

    let ua_w = to_wide_null(&format!("agy-computer-use/{}", env!("CARGO_PKG_VERSION")));
    let host_w = to_wide_null(host);
    let verb_w = to_wide_null("GET");
    let path_w = to_wide_null(&path_and_query);
    let headers_utf16: Vec<u16> =
        "Accept: application/vnd.github+json, application/octet-stream, */*\r\nX-GitHub-Api-Version: 2022-11-28\r\n"
            .encode_utf16()
            .collect();

    // SAFETY: WinHTTP calls use properly null-terminated UTF-16 buffers outliving each call,
    // and every returned HINTERNET handle is wrapped in `WinHttpHandle` for deterministic close.
    unsafe {
        let session_raw = WinHttpOpen(
            PCWSTR(ua_w.as_ptr()),
            WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        );
        if session_raw.is_null() {
            return Err("WinHttpOpen failed".to_string());
        }
        let session = WinHttpHandle(session_raw);

        let t = timeout_ms.max(1000);
        let _ = WinHttpSetTimeouts(session.0, t, t, t, t);

        let connect_raw = WinHttpConnect(session.0, PCWSTR(host_w.as_ptr()), port, 0);
        if connect_raw.is_null() {
            return Err(format!("WinHttpConnect failed for {host}:{port}"));
        }
        let connect = WinHttpHandle(connect_raw);

        let flags = if is_https {
            WINHTTP_FLAG_SECURE
        } else {
            WINHTTP_OPEN_REQUEST_FLAGS(0)
        };
        let req_raw = WinHttpOpenRequest(
            connect.0,
            PCWSTR(verb_w.as_ptr()),
            PCWSTR(path_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            flags,
        );
        if req_raw.is_null() {
            return Err(format!("WinHttpOpenRequest failed for {path_and_query}"));
        }
        let req = WinHttpHandle(req_raw);

        WinHttpSendRequest(req.0, Some(&headers_utf16), None, 0, 0, 0)
            .map_err(|e| format!("Network request failed ({host}): {e}"))?;

        WinHttpReceiveResponse(req.0, std::ptr::null_mut())
            .map_err(|e| format!("Failed receiving HTTP response ({host}): {e}"))?;

        let mut status_code: u32 = 0;
        let mut status_len = std::mem::size_of::<u32>() as u32;
        WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&mut status_code as *mut u32).cast::<c_void>()),
            &mut status_len,
            std::ptr::null_mut(),
        )
        .map_err(|e| format!("WinHttpQueryHeaders failed: {e}"))?;

        let mut out = Vec::new();
        loop {
            let mut avail: u32 = 0;
            WinHttpQueryDataAvailable(req.0, &mut avail)
                .map_err(|e| format!("WinHttpQueryDataAvailable failed: {e}"))?;
            if avail == 0 {
                break;
            }
            let chunk_size = (avail as usize).min(64 * 1024);
            if out.len().saturating_add(chunk_size) > max_bytes {
                return Err(format!(
                    "HTTP response exceeded maximum size limit ({max_bytes} bytes)"
                ));
            }
            let start = out.len();
            out.resize(start + chunk_size, 0);
            let mut read_now: u32 = 0;
            WinHttpReadData(
                req.0,
                out[start..].as_mut_ptr().cast::<c_void>(),
                chunk_size as u32,
                &mut read_now,
            )
            .map_err(|e| format!("WinHttpReadData failed: {e}"))?;
            out.truncate(start + read_now as usize);
            if read_now == 0 {
                break;
            }
        }

        if !(200..300).contains(&status_code) {
            let snippet = String::from_utf8_lossy(&out[..out.len().min(280)]).to_string();
            return Err(format!("HTTP {status_code} from {raw_url}: {snippet}"));
        }
        Ok(out)
    }
}

pub fn parse_release_api_payload(payload: &Value, current_version: &str) -> Result<ReleaseCheckInfo, String> {
    let tag_name = payload
        .get("tag_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "GitHub release response is missing 'tag_name'".to_string())?
        .to_string();
    let latest_clean = tag_name.trim_start_matches(['v', 'V']).to_string();
    let cur_sv = SemVer::parse(current_version)
        .ok_or_else(|| format!("Invalid current SemVer '{current_version}'"))?;
    let lat_sv = SemVer::parse(&latest_clean)
        .ok_or_else(|| format!("Invalid release SemVer tag '{tag_name}'"))?;

    let release_url = payload
        .get("html_url")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| {
            format!("https://github.com/{DEFAULT_GITHUB_REPO}/releases/tag/{tag_name}")
        });
    let published_at = payload
        .get("published_at")
        .and_then(Value::as_str)
        .map(str::to_string);

    let mut zip_url = None;
    let mut sha256_url = None;
    if let Some(assets) = payload.get("assets").and_then(Value::as_array) {
        for asset in assets {
            let name = asset.get("name").and_then(Value::as_str).unwrap_or("");
            let dl = asset
                .get("browser_download_url")
                .and_then(Value::as_str)
                .unwrap_or("");
            if dl.is_empty() {
                continue;
            }
            if name.eq_ignore_ascii_case(RELEASE_ZIP_ASSET_NAME) {
                zip_url = Some(dl.to_string());
            } else if name.eq_ignore_ascii_case(RELEASE_SHA256_ASSET_NAME) {
                sha256_url = Some(dl.to_string());
            }
        }
        // Fallback: accept any `*-windows-x64.zip` asset if renamed in a custom release
        if zip_url.is_none() {
            for asset in assets {
                let name = asset
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let dl = asset
                    .get("browser_download_url")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !dl.is_empty() && name.ends_with("windows-x64.zip") {
                    zip_url = Some(dl.to_string());
                    break;
                }
            }
        }
    }

    Ok(ReleaseCheckInfo {
        current_version: current_version.to_string(),
        latest_version: latest_clean,
        tag_name,
        update_available: lat_sv > cur_sv,
        release_url,
        zip_url,
        sha256_url,
        published_at,
        checked_at_epoch_ms: now_epoch_ms(),
        auto_updated_to: None,
    })
}

pub fn resolve_release_api_url(override_url: Option<&str>) -> String {
    if let Some(u) = override_url.filter(|s| !s.trim().is_empty()) {
        return u.trim().to_string();
    }
    if let Ok(env_u) = env::var("AGY_UPDATE_API_URL") {
        if !env_u.trim().is_empty() {
            return env_u.trim().to_string();
        }
    }
    DEFAULT_RELEASE_API_URL.to_string()
}

pub fn check_latest_release(
    override_api_url: Option<&str>,
    timeout_ms: i32,
) -> Result<ReleaseCheckInfo, String> {
    let api_url = resolve_release_api_url(override_api_url);
    let raw = winhttp_get_bytes(&api_url, timeout_ms, 2 * 1024 * 1024)?;
    let json_val: Value = serde_json::from_slice(&raw)
        .map_err(|e| format!("Invalid JSON from release endpoint: {e}"))?;
    let info = parse_release_api_payload(&json_val, env!("CARGO_PKG_VERSION"))?;
    write_cached_update_info(&info);
    Ok(info)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut s = String::with_capacity(64);
    for b in digest {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

pub fn parse_sha256_text(text: &str) -> Option<String> {
    for line in text.lines() {
        let token = line.split_whitespace().next().unwrap_or("").trim();
        if token.len() == 64 && token.chars().all(|c| c.is_ascii_hexdigit()) {
            return Some(token.to_ascii_lowercase());
        }
    }
    None
}

/// Standard IEEE 802.3 CRC-32 (`0xEDB88320`) used by PKZIP.
pub fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn read_u16_le(buf: &[u8], off: usize) -> Result<u16, String> {
    let slice = buf
        .get(off..off + 2)
        .ok_or_else(|| "Truncated ZIP integer (u16)".to_string())?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(buf: &[u8], off: usize) -> Result<u32, String> {
    let slice = buf
        .get(off..off + 4)
        .ok_or_else(|| "Truncated ZIP integer (u32)".to_string())?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn sanitize_zip_rel_path(raw_name: &str) -> Result<Option<PathBuf>, String> {
    let normalized = raw_name.replace('\\', "/");
    let trimmed = normalized.trim_matches('/');
    if trimmed.is_empty() || normalized.ends_with('/') {
        return Ok(None);
    }
    if normalized.starts_with('/') || normalized.contains(':') {
        return Err(format!("Unsafe ZIP entry path rejected: '{raw_name}'"));
    }
    let mut out = PathBuf::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(format!("Zip-Slip path traversal rejected: '{raw_name}'"));
        }
        out.push(seg);
    }
    if out.as_os_str().is_empty() {
        Ok(None)
    } else {
        Ok(Some(out))
    }
}

/// Pure-Rust PKZIP reader supporting Stored (`0`) and Deflate (`8`) entries via Central Directory,
/// enforcing CRC-32 integrity, Zip-Slip prevention, and uncompressed size caps.
pub fn extract_zip_bytes(zip_bytes: &[u8], dest_dir: &Path) -> Result<Vec<PathBuf>, String> {
    if zip_bytes.len() < 22 {
        return Err("Archive is too small to be a valid ZIP file".to_string());
    }
    // Locate End of Central Directory (EOCD) signature 0x06054b50 from the end of the file
    let min_eocd_off = zip_bytes.len().saturating_sub(22 + 65535);
    let mut eocd_off = None;
    let mut pos = zip_bytes.len() - 22;
    loop {
        if read_u32_le(zip_bytes, pos)? == 0x0605_4B50 {
            let comment_len = read_u16_le(zip_bytes, pos + 20)? as usize;
            if pos + 22 + comment_len == zip_bytes.len() {
                eocd_off = Some(pos);
                break;
            }
        }
        if pos <= min_eocd_off {
            break;
        }
        pos -= 1;
    }
    let eocd = eocd_off.ok_or_else(|| "ZIP End-of-Central-Directory record not found".to_string())?;
    let total_entries = read_u16_le(zip_bytes, eocd + 10)? as usize;
    let cd_size = read_u32_le(zip_bytes, eocd + 12)? as usize;
    let cd_offset = read_u32_le(zip_bytes, eocd + 16)? as usize;
    if cd_offset.saturating_add(cd_size) > eocd {
        return Err("Corrupt ZIP Central Directory bounds".to_string());
    }

    struct RawEntry {
        rel: PathBuf,
        method: u16,
        crc32: u32,
        comp_size: usize,
        uncomp_size: usize,
        local_offset: usize,
    }

    let mut parsed_entries = Vec::with_capacity(total_entries);
    let mut cursor = cd_offset;
    let cd_end = cd_offset + cd_size;
    let mut total_uncompressed: usize = 0;

    for _ in 0..total_entries {
        if cursor + 46 > cd_end || read_u32_le(zip_bytes, cursor)? != 0x0201_4B50 {
            return Err("Invalid ZIP Central Directory entry signature".to_string());
        }
        let flags = read_u16_le(zip_bytes, cursor + 8)?;
        if (flags & 1) != 0 {
            return Err("Encrypted ZIP archives are not supported".to_string());
        }
        let method = read_u16_le(zip_bytes, cursor + 10)?;
        let crc32 = read_u32_le(zip_bytes, cursor + 16)?;
        let comp_size = read_u32_le(zip_bytes, cursor + 20)? as usize;
        let uncomp_size = read_u32_le(zip_bytes, cursor + 24)? as usize;
        let name_len = read_u16_le(zip_bytes, cursor + 28)? as usize;
        let extra_len = read_u16_le(zip_bytes, cursor + 30)? as usize;
        let comment_len = read_u16_le(zip_bytes, cursor + 32)? as usize;
        let local_offset = read_u32_le(zip_bytes, cursor + 42)? as usize;

        let name_start = cursor + 46;
        let name_end = name_start + name_len;
        if name_end + extra_len + comment_len > cd_end {
            return Err("Truncated ZIP Central Directory filename/extra".to_string());
        }
        let raw_name = String::from_utf8_lossy(&zip_bytes[name_start..name_end]);
        cursor = name_end + extra_len + comment_len;

        if uncomp_size > MAX_SINGLE_FILE_BYTES {
            return Err(format!(
                "ZIP entry '{raw_name}' exceeds single-file size limit ({uncomp_size} bytes)"
            ));
        }
        total_uncompressed = total_uncompressed.saturating_add(uncomp_size);
        if total_uncompressed > MAX_TOTAL_UNZIP_BYTES {
            return Err("ZIP archive exceeds total uncompressed size limit".to_string());
        }

        if let Some(rel) = sanitize_zip_rel_path(&raw_name)? {
            parsed_entries.push(RawEntry {
                rel,
                method,
                crc32,
                comp_size,
                uncomp_size,
                local_offset,
            });
        }
    }

    // Detect if all entries share a single top-level wrapper folder (e.g. `agy-computer-use-windows-x64/...`)
    // that is NOT one of our known root directories (`bin`, `extension`, `.agent`, `ffi`, `scripts`).
    let strip_prefix: Option<PathBuf> = if !parsed_entries.is_empty() {
        let first_comp = parsed_entries[0]
            .rel
            .components()
            .next()
            .map(|c| PathBuf::from(c.as_os_str()));
        match first_comp {
            Some(ref candidate) => {
                let cand_str = candidate.to_string_lossy().to_ascii_lowercase();
                let known_root = matches!(
                    cand_str.as_str(),
                    "bin" | "extension" | ".agent" | "ffi" | "scripts" | "plugin"
                );
                if !known_root
                    && parsed_entries.iter().all(|e| {
                        e.rel.components().count() >= 2 && e.rel.starts_with(candidate)
                    })
                {
                    Some(candidate.clone())
                } else {
                    None
                }
            }
            None => None,
        }
    } else {
        None
    };

    fs::create_dir_all(dest_dir)
        .map_err(|e| format!("Failed creating extraction dir '{}': {e}", dest_dir.display()))?;

    let mut written_files = Vec::with_capacity(parsed_entries.len());
    for entry in parsed_entries {
        let lh = entry.local_offset;
        if lh + 30 > zip_bytes.len() || read_u32_le(zip_bytes, lh)? != 0x0403_4B50 {
            return Err("Invalid ZIP Local File Header signature".to_string());
        }
        let lh_name_len = read_u16_le(zip_bytes, lh + 26)? as usize;
        let lh_extra_len = read_u16_le(zip_bytes, lh + 28)? as usize;
        let data_start = lh + 30 + lh_name_len + lh_extra_len;
        let data_end = data_start.saturating_add(entry.comp_size);
        let comp_slice = zip_bytes
            .get(data_start..data_end)
            .ok_or_else(|| "Truncated ZIP compressed data stream".to_string())?;

        let decoded = match entry.method {
            0 => comp_slice.to_vec(),
            8 => {
                let mut decoder =
                    DeflateDecoder::new(comp_slice).take((entry.uncomp_size as u64) + 1);
                let mut buf = Vec::with_capacity(entry.uncomp_size);
                decoder
                    .read_to_end(&mut buf)
                    .map_err(|e| format!("Deflate decompression failed: {e}"))?;
                buf
            }
            other => {
                return Err(format!(
                    "Unsupported ZIP compression method {other} for '{}'",
                    entry.rel.display()
                ))
            }
        };

        if decoded.len() != entry.uncomp_size {
            return Err(format!(
                "ZIP uncompressed length mismatch for '{}' (expected {}, got {})",
                entry.rel.display(),
                entry.uncomp_size,
                decoded.len()
            ));
        }
        let actual_crc = crc32_ieee(&decoded);
        if actual_crc != entry.crc32 {
            return Err(format!(
                "ZIP CRC-32 mismatch for '{}' (expected {:08x}, got {:08x})",
                entry.rel.display(),
                entry.crc32,
                actual_crc
            ));
        }

        let effective_rel = match &strip_prefix {
            Some(pref) => entry
                .rel
                .strip_prefix(pref)
                .unwrap_or(&entry.rel)
                .to_path_buf(),
            None => entry.rel,
        };
        let out_path = dest_dir.join(&effective_rel);
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                format!("Failed creating directory '{}': {e}", parent.display())
            })?;
        }
        fs::write(&out_path, &decoded)
            .map_err(|e| format!("Failed writing '{}': {e}", out_path.display()))?;
        written_files.push(out_path);
    }

    Ok(written_files)
}

#[derive(Debug, Clone)]
pub struct InstallLayout {
    pub root_dir: PathBuf,
    pub bin_dir: PathBuf,
    pub is_cargo_repo: bool,
}

pub fn detect_install_layout(explicit_install_dir: Option<&Path>) -> Result<InstallLayout, String> {
    if let Some(dir) = explicit_install_dir {
        return Ok(InstallLayout {
            root_dir: dir.to_path_buf(),
            bin_dir: dir.join("bin"),
            is_cargo_repo: false,
        });
    }
    let current_exe =
        env::current_exe().map_err(|e| format!("Cannot resolve current executable path: {e}"))?;
    let exe_dir = current_exe
        .parent()
        .ok_or_else(|| "Executable has no parent directory".to_string())?;

    // Check `<root>/target/release/agy-computer-use.exe` (developer/git layout)
    if exe_dir
        .file_name()
        .is_some_and(|n| n.eq_ignore_ascii_case("release") || n.eq_ignore_ascii_case("debug"))
    {
        if let Some(target_dir) = exe_dir.parent() {
            if target_dir
                .file_name()
                .is_some_and(|n| n.eq_ignore_ascii_case("target"))
            {
                if let Some(repo_root) = target_dir.parent() {
                    if repo_root.join("Cargo.toml").is_file() {
                        return Ok(InstallLayout {
                            root_dir: repo_root.to_path_buf(),
                            bin_dir: exe_dir.to_path_buf(),
                            is_cargo_repo: true,
                        });
                    }
                }
            }
        }
    }

    // Check `<root>/bin/agy-computer-use.exe` (standard release install layout)
    if exe_dir
        .file_name()
        .is_some_and(|n| n.eq_ignore_ascii_case("bin"))
    {
        if let Some(root) = exe_dir.parent() {
            return Ok(InstallLayout {
                root_dir: root.to_path_buf(),
                bin_dir: exe_dir.to_path_buf(),
                is_cargo_repo: false,
            });
        }
    }

    // Flat directory fallback (`<root>/agy-computer-use.exe`)
    Ok(InstallLayout {
        root_dir: exe_dir.to_path_buf(),
        bin_dir: exe_dir.to_path_buf(),
        is_cargo_repo: false,
    })
}

pub fn cleanup_stale_old_binaries(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if name.contains(".exe.old") || name.contains(".dll.old") {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Atomically replaces a Windows `.exe` or `.dll` even while it is currently executing/locked
/// by renaming the live file to `<name>.old.<pid>` in the same directory before writing the new binary.
pub fn atomic_replace_binary(src: &Path, dst: &Path) -> Result<(), String> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed creating '{}': {e}", parent.display()))?;
        cleanup_stale_old_binaries(parent);
    }

    let pid = std::process::id();
    let ts = now_epoch_ms();
    let backup = PathBuf::from(format!("{}.old.{pid}.{ts}", dst.display()));
    let mut moved_existing = false;

    if dst.exists() {
        // First attempt direct overwrite if unlocked; if locked (`ERROR_SHARING_VIOLATION` / `ACCESS_DENIED`),
        // rename the running executable out of the way!
        if fs::remove_file(dst).is_err() {
            fs::rename(dst, &backup).map_err(|e| {
                format!(
                    "Failed renaming running binary '{}' -> '{}': {e}",
                    dst.display(),
                    backup.display()
                )
            })?;
            moved_existing = true;
        }
    }

    if let Err(e) = fs::copy(src, dst) {
        if moved_existing {
            let _ = fs::rename(&backup, dst);
        }
        return Err(format!(
            "Failed installing new binary '{}': {e}",
            dst.display()
        ));
    }

    if moved_existing {
        // Best-effort delete if no process handle holds it; otherwise cleaned up on next startup/update.
        let _ = fs::remove_file(&backup);
    }
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    if !src.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(dst)
        .map_err(|e| format!("Failed creating directory '{}': {e}", dst.display()))?;
    let entries =
        fs::read_dir(src).map_err(|e| format!("Failed reading '{}': {e}", src.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("Directory iteration error: {e}"))?;
        let p = entry.path();
        let target = dst.join(entry.file_name());
        if p.is_dir() {
            copy_dir_recursive(&p, &target)?;
        } else {
            fs::copy(&p, &target)
                .map_err(|e| format!("Failed copying '{}' -> '{}': {e}", p.display(), target.display()))?;
        }
    }
    Ok(())
}

pub fn user_home_dir() -> PathBuf {
    env::var("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| agy_local_app_data_dir())
}

pub fn antigravity_plugin_dir() -> PathBuf {
    user_home_dir()
        .join(".gemini")
        .join("config")
        .join("plugins")
        .join("agy-computer-use")
}

pub fn global_mcp_config_path() -> PathBuf {
    user_home_dir()
        .join(".gemini")
        .join("antigravity")
        .join("mcp_config.json")
}

/// Synchronizes the Antigravity plugin bundle (`~/.gemini/config/plugins/agy-computer-use`)
/// and updates `~/.gemini/antigravity/mcp_config.json` (if present) to point to `exe_path`.
pub fn sync_antigravity_plugin_and_mcp(
    root_dir: &Path,
    exe_path: &Path,
    version_str: &str,
    plugin_dst_override: Option<&Path>,
    mcp_config_override: Option<&Path>,
) -> Result<PathBuf, String> {
    let plugin_dst = match plugin_dst_override {
        Some(p) => p.to_path_buf(),
        None => antigravity_plugin_dir(),
    };
    fs::create_dir_all(&plugin_dst)
        .map_err(|e| format!("Failed creating plugin dir '{}': {e}", plugin_dst.display()))?;

    let plugin_json = json!({
        "$schema": "https://antigravity.google/schemas/v1/plugin.json",
        "name": "agy-computer-use",
        "displayName": "Windows Computer Use",
        "version": version_str,
        "repository": format!("https://github.com/{DEFAULT_GITHUB_REPO}"),
        "description": "Pure-Rust Windows UIA3 + Local Windows OCR desktop and signed-in Chrome computer use with Set-of-Marks, 180Hz smooth visual indicators, action diffs and QuickJS workflows.",
        "logo": "assets/logo.svg",
        "suggestedPrompts": [
            "Mở Calculator trên Windows, tính 125 * 48 và kiểm tra kết quả hiển thị",
            "Mở tab mới trong Chrome đang chạy, lướt trang và tóm tắt nội dung chính",
            "Kiểm tra các cửa sổ đang mở trên màn hình và chụp Set-of-Marks cửa sổ cần thao tác"
        ]
    });
    fs::write(
        plugin_dst.join("plugin.json"),
        format!(
            "{}\n",
            serde_json::to_string_pretty(&plugin_json).unwrap_or_default()
        ),
    )
    .map_err(|e| format!("Failed writing plugin.json: {e}"))?;

    let server_entry = json!({
        "command": exe_path.to_string_lossy().to_string(),
        "args": [],
        "tools": {
            "desktop_windows": { "eager": true }
        }
    });
    let plugin_mcp = json!({
        "mcpServers": {
            "agy-computer-use": server_entry.clone()
        }
    });
    fs::write(
        plugin_dst.join("mcp_config.json"),
        format!(
            "{}\n",
            serde_json::to_string_pretty(&plugin_mcp).unwrap_or_default()
        ),
    )
    .map_err(|e| format!("Failed writing plugin mcp_config.json: {e}"))?;

    let agent_src = root_dir.join(".agent");
    for (rel_src, rel_dst) in [
        ("assets/logo.svg", "assets/logo.svg"),
        ("rules/AGENTS.md", "rules/AGENTS.md"),
        ("agents/computer-operator.md", "agents/computer-operator.md"),
        (
            "skills/agy-computer-use/SKILL.md",
            "skills/agy-computer-use/SKILL.md",
        ),
    ] {
        let s = agent_src.join(rel_src);
        if s.is_file() {
            let d = plugin_dst.join(rel_dst);
            if let Some(p) = d.parent() {
                let _ = fs::create_dir_all(p);
            }
            fs::copy(&s, &d)
                .map_err(|e| format!("Failed copying plugin asset '{}': {e}", d.display()))?;
        }
    }

    let refs_dir = plugin_dst
        .join("skills")
        .join("agy-computer-use")
        .join("references");
    let _ = fs::create_dir_all(&refs_dir);
    for (topic, text) in GUIDES {
        let _ = fs::write(refs_dir.join(format!("{topic}.md")), format!("{text}\n"));
    }

    let readme = format!(
        "AGY Computer Use for Windows v{version_str} (Pure Rust)\n\nRuntime binary: {}\nSelf-test (< 1s): \"{}\" --self-test\nUpdate anytime: \"{}\" --update\n\nNOTE FOR AI AGENTS: NEVER run bare agy-computer-use.exe without arguments in shell smoke tests (it waits forever on MCP stdin). Always use --self-test instead.\n",
        exe_path.display(),
        exe_path.display(),
        exe_path.display()
    );
    let _ = fs::write(plugin_dst.join("README.md"), readme);

    // Update user's global `~/.gemini/antigravity/mcp_config.json` without clobbering other servers
    let global_mcp_path = match mcp_config_override {
        Some(p) => p.to_path_buf(),
        None => global_mcp_config_path(),
    };
    let mut root_obj = if global_mcp_path.is_file() {
        fs::read_to_string(&global_mcp_path)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default()
    } else {
        Map::new()
    };
    let mut servers = root_obj
        .get("mcpServers")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    servers.insert("agy-computer-use".to_string(), server_entry);
    root_obj.insert("mcpServers".to_string(), Value::Object(servers));
    if let Some(parent) = global_mcp_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(
        &global_mcp_path,
        format!(
            "{}\n",
            serde_json::to_string_pretty(&Value::Object(root_obj)).unwrap_or_default()
        ),
    );

    Ok(plugin_dst)
}

#[derive(Debug, Clone, Default)]
pub struct UpdateOptions {
    pub check_only: bool,
    pub force: bool,
    pub skip_checksum: bool,
    pub install_dir: Option<PathBuf>,
    pub api_url: Option<String>,
    pub json_output: bool,
    pub plugin_dir_override: Option<PathBuf>,
    pub mcp_config_override: Option<PathBuf>,
    pub skip_extension_setup: bool,
}

pub fn execute_update(opts: &UpdateOptions) -> Result<Value, String> {
    let info = check_latest_release(opts.api_url.as_deref(), 15_000)?;
    if opts.check_only {
        return Ok(json!({
            "ok": true,
            "action": "check",
            "current_version": info.current_version,
            "latest_version": info.latest_version,
            "tag_name": info.tag_name,
            "update_available": info.update_available,
            "release_url": info.release_url,
            "zip_url": info.zip_url,
            "published_at": info.published_at,
        }));
    }

    if !info.update_available && !opts.force {
        return Ok(json!({
            "ok": true,
            "action": "up_to_date",
            "updated": false,
            "current_version": info.current_version,
            "latest_version": info.latest_version,
            "release_url": info.release_url,
            "message": format!("AGY Computer Use đang ở phiên bản mới nhất (v{}).", info.current_version),
        }));
    }

    let zip_url = info.zip_url.as_deref().ok_or_else(|| {
        format!(
            "Bản phát hành {} trên GitHub chưa đính kèm gói '{}'. Hãy tải tại: {}",
            info.tag_name, RELEASE_ZIP_ASSET_NAME, info.release_url
        )
    })?;

    let zip_bytes = winhttp_get_bytes(zip_url, 60_000, 180 * 1024 * 1024)?;
    let actual_sha256 = sha256_hex(&zip_bytes);

    let checksum_verified = if let Some(sha_url) = info.sha256_url.as_deref() {
        let sha_raw = winhttp_get_bytes(sha_url, 15_000, 64 * 1024)?;
        let sha_text = String::from_utf8_lossy(&sha_raw);
        let expected = parse_sha256_text(&sha_text)
            .ok_or_else(|| "Tệp .sha256 của bản phát hành không đúng định dạng.".to_string())?;
        if actual_sha256 != expected {
            return Err(format!(
                "Kiểm tra toàn vẹn SHA-256 thất bại! (mong đợi {expected}, nhận được {actual_sha256})"
            ));
        }
        true
    } else if opts.skip_checksum {
        false
    } else {
        return Err(format!(
            "Bản phát hành {} thiếu tệp kiểm tra toàn vẹn '{}'. Dùng --skip-checksum nếu bạn muốn bỏ qua.",
            info.tag_name, RELEASE_SHA256_ASSET_NAME
        ));
    };

    let layout = detect_install_layout(opts.install_dir.as_deref())?;
    fs::create_dir_all(&layout.root_dir)
        .map_err(|e| format!("Không thể tạo thư mục '{}': {e}", layout.root_dir.display()))?;

    let staging_dir = layout
        .root_dir
        .join(format!(".update-staging-{}-{}", std::process::id(), now_epoch_ms()));
    let apply_res = (|| -> Result<Value, String> {
        extract_zip_bytes(&zip_bytes, &staging_dir)?;

        let staged_exe = if staging_dir.join("bin").join("agy-computer-use.exe").is_file() {
            staging_dir.join("bin").join("agy-computer-use.exe")
        } else if staging_dir.join("agy-computer-use.exe").is_file() {
            staging_dir.join("agy-computer-use.exe")
        } else {
            return Err("Gói cập nhật không chứa tệp thực thi agy-computer-use.exe.".to_string());
        };

        let staged_dll = if staging_dir.join("bin").join("agy_desktop.dll").is_file() {
            Some(staging_dir.join("bin").join("agy_desktop.dll"))
        } else if staging_dir.join("agy_desktop.dll").is_file() {
            Some(staging_dir.join("agy_desktop.dll"))
        } else {
            None
        };

        let dest_exe = layout.bin_dir.join("agy-computer-use.exe");
        atomic_replace_binary(&staged_exe, &dest_exe)?;

        if let Some(ref dll_src) = staged_dll {
            let dest_dll = layout.bin_dir.join("agy_desktop.dll");
            let _ = atomic_replace_binary(dll_src, &dest_dll);
            if layout.is_cargo_repo {
                let ffi_dll = layout.root_dir.join("ffi").join("bin").join("agy_desktop.dll");
                let _ = atomic_replace_binary(dll_src, &ffi_dll);
            }
        }

        // Update bundled support directories (`extension/`, `.agent/`, `ffi/` header, helper scripts)
        if !layout.is_cargo_repo || opts.force {
            for dir_name in ["extension", ".agent"] {
                let s = staging_dir.join(dir_name);
                if s.is_dir() {
                    copy_dir_recursive(&s, &layout.root_dir.join(dir_name))?;
                }
            }
            let staged_header = staging_dir.join("ffi").join("agy_desktop.h");
            if staged_header.is_file() {
                let dst_h = layout.root_dir.join("ffi").join("agy_desktop.h");
                if let Some(p) = dst_h.parent() {
                    let _ = fs::create_dir_all(p);
                }
                let _ = fs::copy(&staged_header, &dst_h);
            }
            for script_name in [
                "install.ps1",
                "caidatnhanh.bat",
                "capnhat.bat",
                "cai-extension-chrome.bat",
                "README.md",
            ] {
                let s = staging_dir.join(script_name);
                if s.is_file() {
                    let _ = fs::copy(&s, layout.root_dir.join(script_name));
                }
            }
        } else {
            // In a git clone without `--force`, still update `extension/` and `.agent/` if `.git` is not dirty
            let git_clean = Command::new("git")
                .args(["-C", &layout.root_dir.to_string_lossy(), "status", "--porcelain", "--", "extension", ".agent"])
                .output()
                .map(|o| o.status.success() && o.stdout.is_empty())
                .unwrap_or(true);
            if git_clean {
                for dir_name in ["extension", ".agent"] {
                    let s = staging_dir.join(dir_name);
                    if s.is_dir() {
                        copy_dir_recursive(&s, &layout.root_dir.join(dir_name))?;
                    }
                }
            }
        }

        let plugin_dir = sync_antigravity_plugin_and_mcp(
            &layout.root_dir,
            &dest_exe,
            &info.latest_version,
            opts.plugin_dir_override.as_deref(),
            opts.mcp_config_override.as_deref(),
        )?;

        let mut ext_bridge_status = Value::Null;
        if !opts.skip_extension_setup {
            if let Ok(out) = Command::new(&dest_exe).arg("--setup-extension").output() {
                if let Ok(parsed) = serde_json::from_slice::<Value>(&out.stdout) {
                    ext_bridge_status = parsed;
                }
            }
        }

        // Refresh cached version state so status immediately reflects the newly installed version
        let mut updated_cache = info.clone();
        updated_cache.current_version = info.latest_version.clone();
        updated_cache.update_available = false;
        write_cached_update_info(&updated_cache);

        Ok(json!({
            "ok": true,
            "action": "updated",
            "updated": true,
            "previous_version": info.current_version,
            "installed_version": info.latest_version,
            "checksum_verified": checksum_verified,
            "sha256": actual_sha256,
            "executable": dest_exe.to_string_lossy().to_string(),
            "install_root": layout.root_dir.to_string_lossy().to_string(),
            "plugin_dir": plugin_dir.to_string_lossy().to_string(),
            "extension_bridge": ext_bridge_status,
            "release_url": info.release_url,
            "message": format!(
                "Đã cập nhật AGY Computer Use từ v{} lên v{}. Bấm 'Refresh MCP servers' (hoặc mở phiên chat mới) trong Antigravity để dùng bản mới.",
                info.current_version, info.latest_version
            ),
        }))
    })();

    let _ = fs::remove_dir_all(&staging_dir);
    apply_res
}

/// CLI entrypoint for `--version`, `--check-update`, and `--update`.
pub fn run_updater_cli(argv: &[String]) -> i32 {
    let json_out = argv.iter().any(|a| a == "--json");
    let is_version = argv
        .first()
        .is_some_and(|a| matches!(a.as_str(), "--version" | "-V"));
    if is_version {
        if json_out {
            println!(
                "{}",
                serde_json::to_string(&json!({
                    "ok": true,
                    "name": "agy-computer-use",
                    "version": env!("CARGO_PKG_VERSION"),
                    "repository": format!("https://github.com/{DEFAULT_GITHUB_REPO}"),
                }))
                .unwrap_or_default()
            );
        } else {
            println!("agy-computer-use {}", env!("CARGO_PKG_VERSION"));
        }
        return 0;
    }

    let check_only = argv
        .iter()
        .any(|a| matches!(a.as_str(), "--check-update" | "check-update" | "--check"));
    let force = argv.iter().any(|a| a == "--force");
    let skip_checksum = argv.iter().any(|a| a == "--skip-checksum");
    let install_dir = argv
        .windows(2)
        .find(|w| w[0] == "--install-dir")
        .map(|w| PathBuf::from(&w[1]));
    let api_url = argv
        .windows(2)
        .find(|w| w[0] == "--api-url")
        .map(|w| w[1].clone());

    let opts = UpdateOptions {
        check_only,
        force,
        skip_checksum,
        install_dir,
        api_url,
        json_output: json_out,
        ..Default::default()
    };

    match execute_update(&opts) {
        Ok(res) => {
            if json_out {
                println!("{}", serde_json::to_string(&res).unwrap_or_default());
            } else if check_only {
                let cur = res["current_version"].as_str().unwrap_or("");
                let lat = res["latest_version"].as_str().unwrap_or("");
                let avail = res["update_available"].as_bool().unwrap_or(false);
                let url = res["release_url"].as_str().unwrap_or("");
                if avail {
                    println!(
                        "[CÓ BẢN MỚI] Đang chạy v{cur} -> Đã có v{lat} ({url})\nChạy `agy-computer-use --update` hoặc mở `capnhat.bat` để nâng cấp ngay."
                    );
                } else {
                    println!("[MỚI NHẤT] AGY Computer Use đang ở phiên bản mới nhất (v{cur}).");
                }
            } else {
                let msg = res["message"].as_str().unwrap_or("Hoàn tất.");
                println!("{msg}");
            }
            0
        }
        Err(err) => {
            if json_out {
                println!(
                    "{}",
                    serde_json::to_string(&json!({
                        "ok": false,
                        "error": {
                            "code": "UPDATE_FAILED",
                            "message": err,
                        }
                    }))
                    .unwrap_or_default()
                );
            } else {
                eprintln!("[LỖI CẬP NHẬT] {err}");
            }
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::DeflateEncoder;
    use flate2::Compression;
    use std::io::Write;
    use std::net::TcpListener;

    /// Minimal pure-Rust ZIP builder for testing both Stored and Deflate entries.
    fn build_test_zip(files: &[(&str, &[u8], bool)]) -> Vec<u8> {
        struct CdRec {
            name: Vec<u8>,
            method: u16,
            crc: u32,
            comp_len: u32,
            uncomp_len: u32,
            lh_off: u32,
        }
        let mut out = Vec::new();
        let mut cd = Vec::new();

        for &(name_str, raw, deflate) in files {
            let name = name_str.as_bytes().to_vec();
            let crc = crc32_ieee(raw);
            let (method, comp) = if deflate {
                let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
                enc.write_all(raw).unwrap();
                (8u16, enc.finish().unwrap())
            } else {
                (0u16, raw.to_vec())
            };
            let lh_off = out.len() as u32;
            out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes()); // version needed
            out.extend_from_slice(&0u16.to_le_bytes()); // flags
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // mtime
            out.extend_from_slice(&0u16.to_le_bytes()); // mdate
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(comp.len() as u32).to_le_bytes());
            out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // extra len
            out.extend_from_slice(&name);
            out.extend_from_slice(&comp);

            cd.push(CdRec {
                name,
                method,
                crc,
                comp_len: comp.len() as u32,
                uncomp_len: raw.len() as u32,
                lh_off,
            });
        }

        let cd_off = out.len() as u32;
        for rec in &cd {
            out.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes()); // version made by
            out.extend_from_slice(&20u16.to_le_bytes()); // version needed
            out.extend_from_slice(&0u16.to_le_bytes()); // flags
            out.extend_from_slice(&rec.method.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&rec.crc.to_le_bytes());
            out.extend_from_slice(&rec.comp_len.to_le_bytes());
            out.extend_from_slice(&rec.uncomp_len.to_le_bytes());
            out.extend_from_slice(&(rec.name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&rec.lh_off.to_le_bytes());
            out.extend_from_slice(&rec.name);
        }
        let cd_size = (out.len() as u32) - cd_off;

        out.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(cd.len() as u16).to_le_bytes());
        out.extend_from_slice(&(cd.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_off.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn semver_comparison_and_sha256_parsing_are_exact() {
        assert!(SemVer::parse("v1.4.0").unwrap() > SemVer::parse("1.3.9").unwrap());
        assert!(SemVer::parse("1.4.0").unwrap() > SemVer::parse("1.4.0-rc.1").unwrap());
        assert_eq!(
            SemVer::parse("v1.4.0").unwrap(),
            SemVer::parse("1.4.0+build5").unwrap()
        );
        let sample_sha =
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855  agy-computer-use-windows-x64.zip\n";
        assert_eq!(
            parse_sha256_text(sample_sha).as_deref(),
            Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
        );
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn zip_extractor_verifies_crc32_strips_wrapper_and_blocks_zip_slip() {
        let bad_zip = build_test_zip(&[("../../evil.txt", b"nope", false)]);
        let tmp = env::temp_dir().join(format!("agy-zip-test-{}", uuid::Uuid::new_v4()));
        let err = extract_zip_bytes(&bad_zip, &tmp).unwrap_err();
        assert!(err.contains("Zip-Slip"));

        let good_zip = build_test_zip(&[
            (
                "agy-computer-use-windows-x64/bin/agy-computer-use.exe",
                b"MZ-FAKE-EXE-BINARY",
                true,
            ),
            (
                "agy-computer-use-windows-x64/extension/manifest.json",
                b"{\"version\":\"99.0.0\"}",
                false,
            ),
        ]);
        let extracted = extract_zip_bytes(&good_zip, &tmp).unwrap();
        assert_eq!(extracted.len(), 2);
        assert_eq!(
            fs::read(tmp.join("bin").join("agy-computer-use.exe")).unwrap(),
            b"MZ-FAKE-EXE-BINARY"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn end_to_end_local_release_server_verifies_sha256_hotswaps_and_syncs_plugin() {
        let zip_bytes = build_test_zip(&[
            ("bin/agy-computer-use.exe", b"MZ-NEW-RELEASE-99.1.0", true),
            ("bin/agy_desktop.dll", b"MZ-NEW-DLL-99.1.0", true),
            (
                "extension/manifest.json",
                b"{\"name\":\"AGY Computer Use\",\"version\":\"99.1.0\"}",
                true,
            ),
            (".agent/assets/logo.svg", b"<svg/>", false),
            (".agent/rules/AGENTS.md", b"# Rules", false),
            (".agent/agents/computer-operator.md", b"# Operator", false),
            (
                ".agent/skills/agy-computer-use/SKILL.md",
                b"# Skill",
                false,
            ),
        ]);
        let zip_sha = sha256_hex(&zip_bytes);
        let sha_file = format!("{zip_sha}  {RELEASE_ZIP_ASSET_NAME}\n").into_bytes();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://127.0.0.1:{}", addr.port());
        let api_json = serde_json::to_vec(&json!({
            "tag_name": "v99.1.0",
            "html_url": format!("{base_url}/releases/v99.1.0"),
            "published_at": "2026-12-10T03:00:00Z",
            "assets": [
                {
                    "name": RELEASE_ZIP_ASSET_NAME,
                    "browser_download_url": format!("{base_url}/download/{RELEASE_ZIP_ASSET_NAME}")
                },
                {
                    "name": RELEASE_SHA256_ASSET_NAME,
                    "browser_download_url": format!("{base_url}/download/{RELEASE_SHA256_ASSET_NAME}")
                }
            ]
        }))
        .unwrap();

        let server_thread = std::thread::spawn(move || {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut req_buf = [0u8; 2048];
                let n = stream.read(&mut req_buf).unwrap_or(0);
                let req_line = String::from_utf8_lossy(&req_buf[..n]);
                let first_line = req_line.lines().next().unwrap_or("");
                let body: &[u8] = if first_line.contains(".sha256") {
                    &sha_file
                } else if first_line.contains(".zip") {
                    &zip_bytes
                } else {
                    &api_json
                };
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(header.as_bytes()).unwrap();
                stream.write_all(body).unwrap();
                let _ = stream.flush();
            }
        });

        let sandbox = env::temp_dir().join(format!("agy-upd-e2e-{}", uuid::Uuid::new_v4()));
        let install_dir = sandbox.join("install");
        let plugin_dir = sandbox.join("plugin");
        let mcp_cfg = sandbox.join("mcp_config.json");
        fs::create_dir_all(install_dir.join("bin")).unwrap();
        fs::write(
            install_dir.join("bin").join("agy-computer-use.exe"),
            b"OLD-BINARY",
        )
        .unwrap();

        let opts = UpdateOptions {
            check_only: false,
            force: false,
            skip_checksum: false,
            install_dir: Some(install_dir.clone()),
            api_url: Some(format!("{base_url}/releases/latest")),
            json_output: true,
            plugin_dir_override: Some(plugin_dir.clone()),
            mcp_config_override: Some(mcp_cfg.clone()),
            skip_extension_setup: true,
        };

        let res = execute_update(&opts).expect("update should succeed");
        server_thread.join().unwrap();

        assert_eq!(res["ok"], true);
        assert_eq!(res["updated"], true);
        assert_eq!(res["installed_version"], "99.1.0");
        assert_eq!(res["checksum_verified"], true);
        assert_eq!(
            fs::read(install_dir.join("bin").join("agy-computer-use.exe")).unwrap(),
            b"MZ-NEW-RELEASE-99.1.0"
        );
        let pjson: Value =
            serde_json::from_str(&fs::read_to_string(plugin_dir.join("plugin.json")).unwrap())
                .unwrap();
        assert_eq!(pjson["version"], "99.1.0");

        let _ = fs::remove_dir_all(&sandbox);
    }
}
