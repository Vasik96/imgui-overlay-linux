//! The overlay always runs as root, because global hotkeys are read from `/dev/input`.
//! Started as a normal user, it relaunches itself through `pkexec` (or `sudo` without it).
//!
//! `pkexec` wipes the environment, so the few variables needed to reach the display are
//! passed as `--env KEY=VALUE` arguments. The program is executed directly (not through
//! `env`) so that the installed polkit policy matches it and the password dialog shows a
//! readable message instead of a command line.

use std::env;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

use anyhow::{bail, Result};

/// Only these reach the root process. Deliberately no VK_*, LD_* or the like: they could
/// make a root process load arbitrary libraries.
const FORWARD_ENV: &[&str] = &[
    "WAYLAND_DISPLAY",
    "XDG_RUNTIME_DIR",
    "XDG_SESSION_TYPE",
    "XDG_CURRENT_DESKTOP",
    "OVERLAY_SCALE",
];

fn find_in_path(name: &str) -> Option<PathBuf> {
    ["/usr/bin", "/bin"]
        .map(|d| PathBuf::from(d).join(name))
        .into_iter()
        .find(|p| p.is_file())
}

fn is_root() -> bool {
    (unsafe { libc::geteuid() }) == 0
}

/// Call first thing in `main`, before any thread exists.
pub fn import_env() {
    if !is_root() {
        return;
    }
    let mut args = env::args_os().skip(1);
    while let Some(arg) = args.next() {
        if arg != "--env" {
            continue;
        }
        let Some(pair) = args.next() else { break };
        let bytes = pair.into_vec();
        let Some(eq) = bytes.iter().position(|b| *b == b'=') else {
            continue;
        };
        let key = OsStr::from_bytes(&bytes[..eq]);
        if FORWARD_ENV.iter().any(|k| key == *k) {
            env::set_var(key, OsStr::from_bytes(&bytes[eq + 1..]));
        }
    }
}

/// The user who started the overlay (set by pkexec / sudo).
pub fn user_id() -> u32 {
    ["PKEXEC_UID", "SUDO_UID"]
        .iter()
        .find_map(|k| env::var(k).ok()?.parse().ok())
        .unwrap_or_else(|| unsafe { libc::getuid() })
}

/// Returns `Ok(())` when already root. Otherwise replaces the process with the elevated
/// copy and never returns (or returns an error if that was impossible).
pub fn ensure_root() -> Result<()> {
    if is_root() {
        return Ok(());
    }
    let exe = env::current_exe()?;
    let mut args: Vec<OsString> = Vec::new();
    for key in FORWARD_ENV {
        if let Some(value) = env::var_os(key) {
            let mut pair = OsString::from(format!("{key}="));
            pair.push(value);
            args.push("--env".into());
            args.push(pair);
        }
    }

    if let Some(pkexec) = find_in_path("pkexec") {
        let err = Command::new(pkexec).arg(&exe).args(&args).exec(); // returns on failure
        eprintln!("pkexec failed to start: {err}");
    } else if unsafe { libc::isatty(0) } == 1 {
        if let Some(sudo) = find_in_path("sudo") {
            let err = Command::new(sudo).arg(&exe).args(&args).exec();
            eprintln!("sudo failed to start: {err}");
        }
    }
    bail!("root is required to read /dev/input; install polkit (pkexec) or run with sudo")
}

/// When started from a file manager there is no terminal, so every message (including
/// errors) would vanish. Send stdout/stderr to `/tmp/imgui-overlay-<uid>.log` instead.
/// Does nothing in a terminal, or as root (which inherits the redirected fds).
pub fn redirect_output_if_no_tty() {
    use std::os::fd::AsRawFd;
    if is_root() || unsafe { libc::isatty(2) } == 1 {
        return;
    }
    let path = format!("/tmp/imgui-overlay-{}.log", unsafe { libc::getuid() });
    if let Ok(f) = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&path)
    {
        unsafe {
            libc::dup2(f.as_raw_fd(), 1);
            libc::dup2(f.as_raw_fd(), 2);
        }
        eprintln!("log: {path}");
    }
}
