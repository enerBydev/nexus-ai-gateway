//! CLI contract for `status` / `stop` (COR-23).
//!
//! The gateway runs in the foreground or under the systemd user unit; there is
//! no daemonizing mode. These tests drive the real binary and a fake
//! `systemctl` on PATH so the behavior is deterministic on any machine.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_nexus-ai-gateway")
}

fn temp_dir(label: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("nig-cli-{label}-{}-{n}", std::process::id()));
    fs::create_dir_all(&dir).expect("temp dir");
    dir
}

/// Run the gateway binary with the fake-systemctl directory first on PATH.
fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(bin())
        .args(args)
        .env("PATH", format!("{}:{}", dir.display(), std::env::var("PATH").unwrap_or_default()))
        .output()
        .expect("run gateway binary")
}

/// Install a fake `systemctl` that reports the unit as active or inactive and
/// records every non-`is-active` invocation in `systemctl.log`.
fn fake_systemctl(dir: &Path, active: bool) {
    let script = format!(
        "#!/bin/sh\n\
         case \"$*\" in\n\
           *is-active*) exit {active_exit} ;;\n\
         esac\n\
         echo \"$@\" >> \"{log}\"\n\
         exit 0\n",
        active_exit = if active { 0 } else { 3 },
        log = dir.join("systemctl.log").display()
    );
    let path = dir.join("systemctl");
    fs::write(&path, script).expect("write fake systemctl");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod");
}

fn spawn_sleeper() -> Child {
    Command::new("sleep").arg("30").spawn().expect("spawn sleep")
}

fn dead_pid() -> u32 {
    let mut child = Command::new("sh").args(["-c", "exit 0"]).spawn().expect("spawn sh");
    let pid = child.id();
    child.wait().expect("reap");
    pid
}

fn pid_file(dir: &Path, pid: u32) -> PathBuf {
    let path = dir.join("gateway.pid");
    fs::write(&path, pid.to_string()).expect("write pid file");
    path
}

fn arg(path: &Path) -> &str {
    path.to_str().expect("utf-8 path")
}

#[test]
fn status_reports_process_from_pid_file() {
    let dir = temp_dir("status-pid");
    let mut child = spawn_sleeper();
    let pid = child.id();
    let pid_file = pid_file(&dir, pid);

    let out = run(&dir, &["status", "--pid-file", arg(&pid_file)]);

    let _ = child.kill();
    let _ = child.wait();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains(&pid.to_string()), "must report the PID: {stdout}");
    assert!(stdout.contains("PID file"), "must say where it came from: {stdout}");
    fs::remove_dir_all(&dir).expect("cleanup");
}

#[test]
fn status_reports_stale_pid_file() {
    let dir = temp_dir("status-stale");
    fake_systemctl(&dir, false);
    let pid_file = pid_file(&dir, dead_pid());

    let out = run(&dir, &["status", "--pid-file", arg(&pid_file)]);

    assert_eq!(out.status.code(), Some(1), "stale PID file must not count as running");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("Stale PID file"), "{stderr}");
    fs::remove_dir_all(&dir).expect("cleanup");
}

#[test]
fn status_rejects_invalid_pid_file() {
    let dir = temp_dir("status-invalid");
    let path = dir.join("gateway.pid");
    fs::write(&path, "not-a-pid\n").expect("write");

    let out = run(&dir, &["status", "--pid-file", arg(&path)]);

    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("Invalid PID"));
    fs::remove_dir_all(&dir).expect("cleanup");
}

#[test]
fn status_uses_systemd_when_no_pid_file() {
    let dir = temp_dir("status-systemd");
    fake_systemctl(&dir, true);
    let missing = dir.join("none.pid");

    let out = run(&dir, &["status", "--pid-file", arg(&missing)]);

    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("systemd"),
        "must name the systemd source"
    );
    fs::remove_dir_all(&dir).expect("cleanup");
}

#[test]
fn status_fails_when_nothing_is_running() {
    let dir = temp_dir("status-none");
    fake_systemctl(&dir, false);
    let missing = dir.join("none.pid");

    let out = run(&dir, &["status", "--pid-file", arg(&missing)]);

    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("not running"));
    fs::remove_dir_all(&dir).expect("cleanup");
}

#[test]
fn stop_terminates_pid_file_process() {
    let dir = temp_dir("stop-pid");
    let mut child = spawn_sleeper();
    let pid = child.id();
    let pid_file = pid_file(&dir, pid);
    // Reap the child from another thread: a zombie still answers `kill -0`,
    // which would make `stop` wait out its whole 30s drain timeout.
    let waiter = std::thread::spawn(move || child.wait().expect("wait for sleep"));

    let out = run(&dir, &["stop", "--pid-file", arg(&pid_file)]);

    let status = waiter.join().expect("waiter");
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert!(!status.success(), "sleep must die from the signal, not exit normally");
    assert!(!pid_file.exists(), "stop must remove the PID file it consumed");
    fs::remove_dir_all(&dir).expect("cleanup");
}

#[test]
fn stop_uses_systemd_when_no_pid_file() {
    let dir = temp_dir("stop-systemd");
    fake_systemctl(&dir, true);
    let missing = dir.join("none.pid");

    let out = run(&dir, &["stop", "--pid-file", arg(&missing)]);

    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let log = fs::read_to_string(dir.join("systemctl.log")).expect("systemctl log");
    assert!(log.contains("--user stop nexus-ai-gateway"), "{log}");
    fs::remove_dir_all(&dir).expect("cleanup");
}

#[test]
fn stop_fails_when_nothing_is_running() {
    let dir = temp_dir("stop-none");
    fake_systemctl(&dir, false);
    let missing = dir.join("none.pid");

    let out = run(&dir, &["stop", "--pid-file", arg(&missing)]);

    assert_eq!(out.status.code(), Some(1));
    fs::remove_dir_all(&dir).expect("cleanup");
}

#[test]
fn daemon_flag_is_rejected() {
    let dir = temp_dir("daemon");
    let out = run(&dir, &["--daemon"]);
    assert_eq!(
        out.status.code(),
        Some(2),
        "clap usage errors exit 2; a half-supported --daemon must not parse: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("--daemon"), "{stderr}");
    fs::remove_dir_all(&dir).expect("cleanup");
}
