//! File-level transactions shared by the native installer and self-updater.
use serde_json::{Map, Value};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(0);

// An exclusively-created sibling directory keeps staging, destination and rollback
// on the same volume, without ever truncating the live file.
struct Stage(PathBuf);

fn stage_parent(dst: &Path) -> io::Result<&Path> {
    match dst.parent() {
        Some(p) if p.as_os_str().is_empty() => Ok(Path::new(".")),
        Some(p) => Ok(p),
        None => Err(io::ErrorKind::InvalidInput.into()),
    }
}

impl Stage {
    fn new(dst: &Path) -> io::Result<Self> {
        let parent = stage_parent(dst)?;
        fs::create_dir_all(parent)?;
        loop {
            let dir = parent.join(format!(
                ".agy-stage-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            #[cfg(unix)]
            let created = {
                use std::os::unix::fs::DirBuilderExt;
                fs::DirBuilder::new().mode(0o700).create(&dir)
            };
            #[cfg(not(unix))]
            let created = fs::create_dir(&dir);
            match created {
                Ok(()) => return Ok(Self(dir)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0.join("new"));
        // Never remove "previous" here: it may be the only recoverable copy.
        let _ = fs::remove_dir(&self.0);
    }
}

fn existing_regular(dst: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(dst) {
        Ok(md) if md.is_file() => Ok(Some(md)),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn replace(
    src: &Path,
    dst: &Path,
    rename: impl Fn(&Path, &Path) -> io::Result<()>,
    allow_locked_fallback: bool,
) -> io::Result<()> {
    let existing = existing_regular(dst)?;
    let stage = Stage::new(dst)?;
    let new = stage.0.join("new");
    {
        let mut source = File::open(src)?;
        let perms = source.metadata()?.permissions();
        let mut staged = File::create_new(&new)?;
        io::copy(&mut source, &mut staged)?;
        staged.sync_all()?;
        staged.set_permissions(perms)?;
    } // Close the staged file before any rename (important on Windows).
    match rename(&new, dst) {
        Ok(()) => return Ok(()),
        Err(e)
            if allow_locked_fallback
                && existing.is_some()
                && (e.kind() == io::ErrorKind::PermissionDenied
                    || matches!(e.raw_os_error(), Some(32 | 33 | 1224))) => {}
        Err(e) => return Err(e),
    }
    // Windows can refuse replacement of a running executable while permitting
    // its rename. Do NOT unlink the live file. Keep it until install succeeds.
    let old = stage.0.join("previous");
    rename(dst, &old)?;
    if let Err(install) = rename(&new, dst) {
        if let Err(restore) = rename(&old, dst) {
            return Err(io::Error::new(install.kind(), format!(
                "install failed: {install}; restore failed: {restore}; previous file retained at '{}'",
                old.display())));
        }
        return Err(install);
    }
    // A running Windows binary may remain mapped. Mark the *retired* file for
    // the normal delayed cleanup; never mark a file needed for rollback.
    if fs::remove_file(&old).is_err() {
        if let Some(name) = dst.file_name() {
            let mut retired = name.to_os_string();
            retired.push(format!(
                ".old.{}.{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::rename(&old, dst.with_file_name(retired));
        }
    }
    Ok(())
}

pub fn replace_binary(src: &Path, dst: &Path) -> Result<(), String> {
    replace(src, dst, |a, b| fs::rename(a, b), cfg!(windows))
        .map_err(|e| format!("Failed replacing '{}': {e}", dst.display()))
}

fn write_staged(dst: &Path, bytes: &[u8], permissions: Option<fs::Permissions>) -> io::Result<()> {
    let stage = Stage::new(dst)?;
    let path = stage.0.join("new");
    let mut options = File::options();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut f = options.open(&path)?;
    f.write_all(bytes)?;
    if let Some(p) = permissions {
        f.set_permissions(p)?;
    }
    f.sync_all()?;
    drop(f);
    fs::rename(&path, dst)
}

/// Only register our own server; malformed or unreadable existing data is an
/// error, never an empty config. Back up the original bytes before replacement.
pub fn register_mcp_server(path: &Path, entry: Value) -> Result<(), String> {
    register(path, entry).map_err(|e| format!("Cannot update MCP config '{}': {e}", path.display()))
}

fn register(path: &Path, entry: Value) -> io::Result<()> {
    let md = existing_regular(path)?;
    let original = match &md {
        Some(md) => {
            if md.permissions().readonly() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "config is read-only",
                ));
            }
            Some(fs::read(path)?)
        }
        None => None,
    };
    let mut root: Value = match &original {
        Some(bytes) => {
            serde_json::from_slice(bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes))
                .map_err(|e| {
                    io::Error::new(io::ErrorKind::InvalidData, format!("invalid JSON: {e}"))
                })?
        }
        None => Value::Object(Map::new()),
    };
    let obj = root
        .as_object_mut()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "root must be an object"))?;
    let servers = obj
        .entry("mcpServers")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "mcpServers must be an object")
        })?;
    if servers.get("agy-computer-use") == Some(&entry) {
        return Ok(());
    }
    servers.insert("agy-computer-use".into(), entry);
    let mut new = serde_json::to_vec_pretty(&root).map_err(io::Error::other)?;
    new.push(b'\n');
    if let Some(bytes) = &original {
        if fs::read(path)? != *bytes {
            return Err(io::Error::other(
                "config changed during registration; retry",
            ));
        }
        let mut backup = path.as_os_str().to_os_string();
        backup.push(".bak");
        let backup = PathBuf::from(backup);
        existing_regular(&backup)?;
        write_staged(&backup, bytes, md.as_ref().map(|m| m.permissions()))?;
        if fs::read(path)? != *bytes {
            return Err(io::Error::other(
                "config changed during registration; retry",
            ));
        }
    }
    write_staged(path, &new, md.map(|m| m.permissions()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::Cell;
    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            loop {
                let dir = std::env::temp_dir().join(format!(
                    "agy-test-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                match fs::create_dir(&dir) {
                    Ok(()) => return Self(dir),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("cannot create temp directory: {e}"),
                }
            }
        }
        fn dst(&self) -> PathBuf {
            self.0.join("app.exe")
        }
        fn cfg(&self) -> PathBuf {
            self.0.join("mcp_config.json")
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn merge_keeps_other_servers_and_top_level_keys_and_backs_up_exact_bytes() {
        let t = Temp::new();
        let old = br#"{ "mcpServers": { "other": {"args":["xyz"]} }, "extra":true }"#;
        fs::write(t.cfg(), old).unwrap();
        let entry = json!({"command":"new.exe"});
        register_mcp_server(&t.cfg(), entry.clone()).unwrap();
        assert_eq!(fs::read(t.0.join("mcp_config.json.bak")).unwrap(), old);
        let now: Value = serde_json::from_slice(&fs::read(t.cfg()).unwrap()).unwrap();
        assert_eq!(
            now,
            json!({"mcpServers":{"other":{"args":["xyz"]},"agy-computer-use":entry},"extra":true})
        );
        register_mcp_server(&t.cfg(), entry).unwrap();
        assert_eq!(fs::read(t.0.join("mcp_config.json.bak")).unwrap(), old); // no-op
    }
    #[test]
    fn malformed_config_is_never_overwritten() {
        let t = Temp::new();
        for bytes in [
            "",
            "{",
            "null",
            "[]",
            r#"{"mcpServers":null}"#,
            r#"{"mcpServers":[]}"#,
        ] {
            fs::write(t.cfg(), bytes).unwrap();
            assert!(register_mcp_server(&t.cfg(), json!({})).is_err());
            assert_eq!(fs::read_to_string(t.cfg()).unwrap(), bytes);
        }
        assert!(!t.0.join("mcp_config.json.bak").exists());
    }
    #[test]
    fn new_config_is_created_and_missing_servers_are_allowed() {
        let t = Temp::new();
        let path = t.0.join("nested").join("mcp_config.json");
        register_mcp_server(&path, json!("first")).unwrap();
        assert!(!path.with_extension("json.bak").exists());
        fs::write(&path, b"{\"keep\":42}").unwrap();
        register_mcp_server(&path, json!("second")).unwrap();
        let cfg: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(cfg["keep"], 42);
        assert_eq!(cfg["mcpServers"]["agy-computer-use"], "second");
    }
    #[test]
    fn read_or_backup_failures_are_reported_without_rewriting() {
        let t = Temp::new();
        fs::create_dir(t.cfg()).unwrap();
        assert!(register_mcp_server(&t.cfg(), json!({})).is_err());
        assert!(t.cfg().is_dir());
        fs::remove_dir(t.cfg()).unwrap();
        fs::write(t.cfg(), b"{\"keep\":123}").unwrap();
        fs::create_dir(t.0.join("mcp_config.json.bak")).unwrap();
        assert!(register_mcp_server(&t.cfg(), json!({})).is_err());
        assert_eq!(fs::read(t.cfg()).unwrap(), b"{\"keep\":123}");
    }
    #[test]
    fn new_install_then_replacement_from_staged_bytes() {
        let t = Temp::new();
        let src = t.0.join("payload");
        fs::write(&src, b"v1").unwrap();
        replace_binary(&src, &t.dst()).unwrap();
        fs::write(&src, b"v2").unwrap();
        replace_binary(&src, &t.dst()).unwrap();
        assert_eq!(fs::read(t.dst()).unwrap(), b"v2");
        assert_eq!(fs::read_dir(&t.0).unwrap().count(), 2);
    }
    #[test]
    fn failed_staging_or_publish_leaves_old_binary_in_place() {
        let t = Temp::new();
        let src = t.0.join("payload");
        fs::write(t.dst(), b"v1").unwrap();
        assert!(replace_binary(&src, &t.dst()).is_err());
        fs::write(&src, b"v2").unwrap();
        assert!(replace(
            &src,
            &t.dst(),
            |_, _| Err(io::Error::other("simulated publish failure")),
            true
        )
        .is_err());
        assert_eq!(fs::read(t.dst()).unwrap(), b"v1");
        assert_eq!(fs::read_dir(&t.0).unwrap().count(), 2);
    }
    #[test]
    fn locked_binary_can_be_retired_or_restored_and_failed_restore_is_recoverable() {
        for failing in [0, 2, 3, 4] {
            let t = Temp::new();
            let src = t.0.join("payload");
            fs::write(t.dst(), b"v1").unwrap();
            fs::write(&src, b"v2").unwrap();
            let calls = Cell::new(0);
            let result = replace(
                &src,
                &t.dst(),
                |a, b| {
                    let n = calls.get() + 1;
                    calls.set(n);
                    if n == 1 {
                        return Err(io::ErrorKind::PermissionDenied.into());
                    }
                    if n == failing || (failing == 4 && n == 3) {
                        return Err(io::Error::other("injected failure"));
                    }
                    fs::rename(a, b)
                },
                true,
            );
            match failing {
                0 => {
                    result.unwrap();
                    assert_eq!(fs::read(t.dst()).unwrap(), b"v2");
                }
                2 | 3 => {
                    assert!(result.is_err());
                    assert_eq!(fs::read(t.dst()).unwrap(), b"v1");
                }
                4 => {
                    let err = result.unwrap_err().to_string();
                    let recovery = fs::read_dir(&t.0)
                        .unwrap()
                        .flatten()
                        .map(|e| e.path().join("previous"))
                        .find(|p| p.is_file())
                        .unwrap();
                    assert!(err.contains(&recovery.display().to_string()));
                    assert_eq!(fs::read(recovery).unwrap(), b"v1");
                }
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn stage_parent_handles_bare_filenames_and_nested_paths() {
        assert_eq!(stage_parent(Path::new("app.exe")).unwrap(), Path::new("."));
        assert_eq!(
            stage_parent(Path::new("bin/app.exe")).unwrap(),
            Path::new("bin")
        );
        assert!(stage_parent(Path::new("/")).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn unshareable_windows_handle_preserves_existing_binary() {
        use std::os::windows::fs::OpenOptionsExt;
        let t = Temp::new();
        fs::write(t.dst(), b"old").unwrap();
        let source = t.0.join("payload");
        fs::write(&source, b"new").unwrap();
        let lock = File::options()
            .read(true)
            .share_mode(0)
            .open(t.dst())
            .unwrap();
        assert!(replace_binary(&source, &t.dst()).is_err());
        drop(lock);
        assert_eq!(fs::read(t.dst()).unwrap(), b"old");
    }
}
