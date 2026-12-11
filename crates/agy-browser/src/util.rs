use agy_protocol::{fold_search_text, AgyError, AgyResult};
use rand::RngCore;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use unicode_normalization::char::is_combining_mark;
use unicode_normalization::UnicodeNormalization;

pub const AGY_EXTENSION_ID: &str = "mpgcmkbhhailhoejnoojlllppnibibok";
pub const AGY_EXTENSION_ORIGIN: &str = "chrome-extension://mpgcmkbhhailhoejnoojlllppnibibok";
pub const AGY_NATIVE_HOST_NAME: &str = "com.antigravity.computer_use";
pub const DEFAULT_BANNER_CAPTION: &str = "Antigravity is using your computer  ·  ESC to cancel";

/// Generates `byte_len` cryptographically random bytes encoded as lowercase hex.
pub fn random_hex(byte_len: usize) -> String {
    let mut bytes = vec![0u8; byte_len];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    let mut out = String::with_capacity(byte_len * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Truncates a string to at most `limit` UTF-16 code units without splitting surrogate pairs
/// (bounded UTF-16 truncation).
pub fn bounded(text: &str, limit: usize) -> String {
    let mut utf16_count = 0usize;
    let mut byte_end = 0usize;
    for ch in text.chars() {
        let ch_len16 = ch.len_utf16();
        if utf16_count + ch_len16 > limit {
            break;
        }
        utf16_count += ch_len16;
        byte_end += ch.len_utf8();
    }
    text[..byte_end].to_string()
}

/// Returns `%LOCALAPPDATA%\agy-computer-use` (or `%TEMP%\agy-computer-use` fallback).
pub fn agy_app_data_dir() -> PathBuf {
    let base = env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir);
    base.join("agy-computer-use")
}

/// Returns `%LOCALAPPDATA%\agy-computer-use\extension-hub.json` (or `AGY_EXTENSION_HUB_STATE_FILE` override in tests).
pub fn hub_state_file_path() -> PathBuf {
    if let Some(override_path) = env::var_os("AGY_EXTENSION_HUB_STATE_FILE") {
        if !override_path.is_empty() {
            return PathBuf::from(override_path);
        }
    }
    agy_app_data_dir().join("extension-hub.json")
}

/// Locates the unpacked `extension` directory beside the binary or repository root.
pub fn agy_extension_dir() -> PathBuf {
    if let Some(override_dir) = env::var_os("AGY_EXTENSION_DIR") {
        if !override_dir.is_empty() {
            return PathBuf::from(override_dir);
        }
    }
    if let Ok(exe) = env::current_exe() {
        let mut dir_opt = exe.parent();
        for _ in 0..4 {
            if let Some(dir) = dir_opt {
                let candidate = dir.join("extension");
                if candidate.join("manifest.json").is_file() {
                    return candidate;
                }
                dir_opt = dir.parent();
            }
        }
    }
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    if let Some(repo_root) = manifest_dir.parent().and_then(Path::parent) {
        let candidate = repo_root.join("extension");
        if candidate.exists() {
            return candidate;
        }
    }
    agy_app_data_dir().join("extension")
}

/// Returns true when `AGY_DESKTOP_TEST_SCOPE` is a 32-char hex nonce.
pub fn is_test_scope() -> bool {
    let Ok(val) = env::var("AGY_DESKTOP_TEST_SCOPE") else {
        return false;
    };
    val.len() == 32 && val.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Returns true when `AGY_DESKTOP_TEST_SCOPE` is set to any non-empty string.
pub fn has_any_test_scope() -> bool {
    env::var("AGY_DESKTOP_TEST_SCOPE")
        .map(|s| !s.is_empty())
        .unwrap_or(false)
}

/// Builds a JavaScript-compatible regex pattern string matching Vietnamese and Latin diacritics,
///
pub fn build_diacritic_regex_pattern(query: &str) -> Option<String> {
    let trimmed = query.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 160 {
        return None;
    }

    let mut base = String::with_capacity(trimmed.len());
    for ch in trimmed.nfd() {
        if is_combining_mark(ch) {
            continue;
        }
        match ch {
            '\u{0110}' | '\u{0111}' => base.push('d'),
            _ => base.push(ch),
        }
    }

    let mut pattern = String::new();
    let mut in_space = false;
    for ch in base.chars() {
        if ch.is_whitespace() {
            if !in_space {
                pattern.push_str("\\s+");
                in_space = true;
            }
            continue;
        }
        in_space = false;
        let lower = ch.to_ascii_lowercase();
        let class = match lower {
            'a' => Some("[aàáảãạăằắẳẵặâầấẩẫậäåæ][\\u0300-\\u036f]*"),
            'c' => Some("[cçćč][\\u0300-\\u036f]*"),
            'd' => Some("[dđðď][\\u0300-\\u036f]*"),
            'e' => Some("[eèéẻẽẹêềếểễệë][\\u0300-\\u036f]*"),
            'i' => Some("[iìíỉĩịïî][\\u0300-\\u036f]*"),
            'n' => Some("[nñńň][\\u0300-\\u036f]*"),
            'o' => Some("[oòóỏõọôồốổỗộơờớởỡợöøőœ][\\u0300-\\u036f]*"),
            's' => Some("[sśšş][\\u0300-\\u036f]*"),
            'u' => Some("[uùúủũụưừứửữựüûűů][\\u0300-\\u036f]*"),
            'y' => Some("[yỳýỷỹỵÿ][\\u0300-\\u036f]*"),
            'z' => Some("[zźżž][\\u0300-\\u036f]*"),
            _ => None,
        };
        if let Some(cls) = class {
            pattern.push_str(cls);
        } else if ch.is_ascii_alphabetic() {
            escape_js_regex_char(&mut pattern, ch);
            pattern.push_str("[\\u0300-\\u036f]*");
        } else {
            escape_js_regex_char(&mut pattern, ch);
        }
    }

    if pattern.is_empty() {
        None
    } else {
        Some(pattern)
    }
}

fn escape_js_regex_char(out: &mut String, ch: char) {
    if matches!(
        ch,
        '.' | '*' | '+' | '?' | '^' | '$' | '{' | '}' | '(' | ')' | '|' | '[' | ']' | '\\' | '/'
    ) {
        out.push('\\');
    }
    out.push(ch);
}

pub fn fold_ocr(s: &str) -> String {
    fold_search_text(s)
}

/// Checks whether the AGY Computer Use Chrome Extension (`mpgcmkbhhailhoejnoojlllppnibibok`)
/// is installed and enabled inside a Chrome profile directory (`Secure Preferences` / `Preferences`).
pub fn is_extension_installed_in_chrome_profile(profile_dir_path: &Path) -> bool {
    for file_name in ["Secure Preferences", "Preferences"] {
        let prefs_path = profile_dir_path.join(file_name);
        if !prefs_path.is_file() {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&prefs_path) else {
            continue;
        };
        let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        let Some(rec) = parsed
            .get("extensions")
            .and_then(|e| e.get("settings"))
            .and_then(|s| s.get(AGY_EXTENSION_ID))
            .and_then(serde_json::Value::as_object)
        else {
            continue;
        };
        if rec.get("state").and_then(serde_json::Value::as_i64) == Some(0) {
            return false;
        }
        if let Some(reasons) = rec.get("disable_reasons") {
            if let Some(arr) = reasons.as_array() {
                if !arr.is_empty() {
                    return false;
                }
            } else if let Some(num) = reasons.as_i64() {
                if num != 0 {
                    return false;
                }
            }
        }
        return true;
    }
    false
}

/// Lists Chrome profile directory names (`Default`, `Profile 1`, ...) where the AGY extension is installed.
pub fn find_chrome_profiles_with_extension(user_data_dir: Option<&Path>) -> Vec<String> {
    let default_dir = env::var_os("LOCALAPPDATA").map(|base| {
        PathBuf::from(base)
            .join("Google")
            .join("Chrome")
            .join("User Data")
    });
    let Some(dir) = user_data_dir.map(Path::to_path_buf).or(default_dir) else {
        return Vec::new();
    };
    if !dir.is_dir() {
        return Vec::new();
    }
    let local_state_path = dir.join("Local State");
    let mut installed = Vec::new();
    if local_state_path.is_file() {
        if let Ok(raw) = fs::read_to_string(&local_state_path) {
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&raw) {
                if let Some(cache) = parsed
                    .get("profile")
                    .and_then(|p| p.get("info_cache"))
                    .and_then(serde_json::Value::as_object)
                {
                    for prof_dir in cache.keys() {
                        if is_chrome_profile_dir_name(prof_dir)
                            && is_extension_installed_in_chrome_profile(&dir.join(prof_dir))
                        {
                            installed.push(prof_dir.clone());
                        }
                    }
                    return installed;
                }
            }
        }
    }
    if is_extension_installed_in_chrome_profile(&dir.join("Default")) {
        installed.push("Default".to_string());
    }
    installed
}

pub fn is_chrome_profile_dir_name(name: &str) -> bool {
    if name == "Default" {
        return true;
    }
    if let Some(rest) = name.strip_prefix("Profile ") {
        return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

pub fn find_chrome_executable() -> Option<PathBuf> {
    let candidates = [
        env::var_os("PROGRAMFILES").map(|p| {
            PathBuf::from(p)
                .join("Google")
                .join("Chrome")
                .join("Application")
                .join("chrome.exe")
        }),
        env::var_os("PROGRAMFILES(X86)").map(|p| {
            PathBuf::from(p)
                .join("Google")
                .join("Chrome")
                .join("Application")
                .join("chrome.exe")
        }),
        env::var_os("LOCALAPPDATA").map(|p| {
            PathBuf::from(p)
                .join("Google")
                .join("Chrome")
                .join("Application")
                .join("chrome.exe")
        }),
    ];
    candidates.into_iter().flatten().find(|p| p.is_file())
}

pub fn find_edge_executable() -> Option<PathBuf> {
    let candidates = [
        env::var_os("PROGRAMFILES(X86)").map(|p| {
            PathBuf::from(p)
                .join("Microsoft")
                .join("Edge")
                .join("Application")
                .join("msedge.exe")
        }),
        env::var_os("PROGRAMFILES").map(|p| {
            PathBuf::from(p)
                .join("Microsoft")
                .join("Edge")
                .join("Application")
                .join("msedge.exe")
        }),
        env::var_os("LOCALAPPDATA").map(|p| {
            PathBuf::from(p)
                .join("Microsoft")
                .join("Edge")
                .join("Application")
                .join("msedge.exe")
        }),
    ];
    candidates.into_iter().flatten().find(|p| p.is_file())
}

pub fn validate_profile_name(name: &str) -> AgyResult<()> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 || !bytes[0].is_ascii_alphanumeric() {
        return Err(AgyError::invalid_argument("Invalid profile name."));
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
    {
        return Err(AgyError::invalid_argument("Invalid profile name."));
    }
    Ok(())
}

pub fn normalize_key_part(part: &str) -> &str {
    match part {
        "Ctrl" => "Control",
        "Esc" => "Escape",
        "Up" => "ArrowUp",
        "Down" => "ArrowDown",
        "Left" => "ArrowLeft",
        "Right" => "ArrowRight",
        other => other,
    }
}

/// Quotes a command-line argument according to Windows `CommandLineToArgvW` rules.
pub(crate) fn quote_win_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.bytes().any(|b| matches!(b, b' ' | b'\t' | b'"')) {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Spawns a detached background process without inheriting any parent `stdout`/`stderr` pipes.
pub(crate) fn spawn_detached_no_inherit(exe: &Path, args: &[&str]) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::{
            CreateProcessW, CREATE_NO_WINDOW, DETACHED_PROCESS, PROCESS_INFORMATION, STARTF_USESHOWWINDOW,
            STARTUPINFOW,
        };
        use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
        use windows_core::{PCWSTR, PWSTR};

        let exe_str = exe.to_string_lossy();
        let mut cmdline = quote_win_arg(&exe_str);
        for a in args {
            cmdline.push(' ');
            cmdline.push_str(&quote_win_arg(a));
        }

        let app_wide: Vec<u16> = exe_str.encode_utf16().chain(std::iter::once(0)).collect();
        let mut cmd_wide: Vec<u16> = cmdline.encode_utf16().chain(std::iter::once(0)).collect();
        let startup = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            dwFlags: STARTF_USESHOWWINDOW,
            wShowWindow: SW_HIDE.0 as u16,
            ..Default::default()
        };
        let mut proc_info = PROCESS_INFORMATION::default();
        // SAFETY: `app_wide` and `cmd_wide` remain valid NUL-terminated UTF-16 buffers across
        // `CreateProcessW`; `bInheritHandles = false` guarantees the detached daemon never holds
        // parent stdout/stderr pipes open, and both returned handles are closed immediately.
        unsafe {
            CreateProcessW(
                PCWSTR(app_wide.as_ptr()),
                PWSTR(cmd_wide.as_mut_ptr()),
                None,
                None,
                false,
                CREATE_NO_WINDOW | DETACHED_PROCESS,
                None,
                PCWSTR::null(),
                &startup,
                &mut proc_info,
            )
            .map_err(|e| std::io::Error::other(format!("CreateProcessW failed: {e}")))?;
            let _ = CloseHandle(proc_info.hThread);
            let _ = CloseHandle(proc_info.hProcess);
        }
        Ok(())
    }

    #[cfg(not(windows))]
    {
        use std::process::{Command, Stdio};
        Command::new(exe)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::quote_win_arg;

    #[test]
    fn quote_win_arg_handles_spaces_quotes_and_trailing_backslashes() {
        assert_eq!(quote_win_arg("--extension-hub-daemon"), "--extension-hub-daemon");
        assert_eq!(quote_win_arg(""), "\"\"");
        assert_eq!(
            quote_win_arg(r#"C:\Program Files\AGY\"#),
            r#""C:\Program Files\AGY\\""#
        );
        assert_eq!(quote_win_arg(r#"say "hi""#), r#""say \"hi\"""#);
    }
}
