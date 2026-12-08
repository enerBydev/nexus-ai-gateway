//! XDG-aware paths for persistent state, data and runtime files (SEC-12).
//!
//! Nothing is written to world-writable `/tmp` by default. `HOME`-less
//! environments fall back to a private process directory only so the gateway can
//! still start; secrets remain governed by the telemetry configuration.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

pub(crate) const APP: &str = "nexus-ai-gateway";

fn resolve_dir(xdg: Option<&OsStr>, home: Option<&OsStr>, fallback: &str) -> Option<PathBuf> {
    if let Some(value) = xdg.filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(value));
    }
    home.filter(|value| !value.is_empty()).map(|home| PathBuf::from(home).join(fallback))
}

fn env_dir(var: &str, fallback: &str) -> PathBuf {
    let xdg = std::env::var_os(var);
    let home = std::env::var_os("HOME");
    resolve_dir(xdg.as_deref(), home.as_deref(), fallback)
        .unwrap_or_else(|| std::env::temp_dir().join(format!("{APP}-{}", std::process::id())))
        .join(APP)
}

/// Persistent state: logs, PID file and scan snapshot.
pub(crate) fn state_dir() -> PathBuf {
    env_dir("XDG_STATE_HOME", ".local/state")
}

/// Runtime directory: prefers `XDG_RUNTIME_DIR`, falls back to state.
pub(crate) fn runtime_dir() -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR").filter(|value| !value.is_empty()) {
        Some(runtime) => PathBuf::from(runtime).join(APP),
        None => state_dir(),
    }
}

pub(crate) fn pid_file() -> PathBuf {
    runtime_dir().join("nexus-ai-gateway.pid")
}

pub(crate) fn log_file() -> PathBuf {
    state_dir().join("nexus-ai-gateway.log")
}

pub(crate) fn scan_snapshot() -> PathBuf {
    state_dir().join("scan.json")
}

/// Create a directory with owner-only permissions when possible.
pub(crate) fn ensure_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    #[test]
    fn xdg_overrides_home() {
        let dir =
            resolve_dir(Some(OsStr::new("/xdg")), Some(OsStr::new("/home/u")), ".local/state");
        assert_eq!(dir, Some(PathBuf::from("/xdg")));
    }

    #[test]
    fn home_is_used_without_xdg() {
        let dir = resolve_dir(None, Some(OsStr::new("/home/u")), ".local/state");
        assert_eq!(dir, Some(PathBuf::from("/home/u/.local/state")));
    }

    #[test]
    fn empty_values_are_ignored() {
        let empty = OsString::new();
        assert_eq!(resolve_dir(Some(&empty), Some(&empty), ".local/state"), None);
    }

    #[test]
    fn default_paths_end_with_app_namespace() {
        static ENV_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let previous_state = std::env::var_os("XDG_STATE_HOME");
        let previous_runtime = std::env::var_os("XDG_RUNTIME_DIR");
        std::env::set_var("XDG_STATE_HOME", "/tmp/state-test");
        std::env::set_var("XDG_RUNTIME_DIR", "/tmp/runtime-test");
        assert_eq!(state_dir(), PathBuf::from("/tmp/state-test").join(APP));
        assert_eq!(
            pid_file(),
            PathBuf::from("/tmp/runtime-test").join(APP).join("nexus-ai-gateway.pid")
        );
        match previous_state {
            Some(value) => std::env::set_var("XDG_STATE_HOME", value),
            None => std::env::remove_var("XDG_STATE_HOME"),
        }
        match previous_runtime {
            Some(value) => std::env::set_var("XDG_RUNTIME_DIR", value),
            None => std::env::remove_var("XDG_RUNTIME_DIR"),
        }
    }
}
