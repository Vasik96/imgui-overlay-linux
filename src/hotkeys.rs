//! Global hotkeys, read from `/dev/input` (evdev). Keyboards are only listened to, never
//! grabbed, so applications still receive the keys too. The bindings are changed inside the
//! overlay and saved in `/var/lib/imgui-overlay/` (root-owned, one file per user).

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context as _, Result};
use smithay_client_toolkit::reexports::calloop::channel::Sender;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    ToggleMenu,
    Quit,
}

pub const ACTIONS: [(Action, &str, &str); 2] = [
    (Action::ToggleMenu, "toggle-menu", "Show / hide"),
    (Action::Quit, "quit", "Quit"),
];

const CTRL: u8 = 1;
const SHIFT: u8 = 2;
const ALT: u8 = 4;
const SUPER: u8 = 8;
const MOD_NAMES: [(u8, &str); 4] = [(CTRL, "Ctrl"), (SHIFT, "Shift"), (ALT, "Alt"), (SUPER, "Super")];

const EV_KEY: u16 = 1;
const KEY_ESC: u16 = 1;
const KEY_A: u16 = 30;
const KEY_END: u16 = 107;
const KEY_INSERT: u16 = 110;
const EVENT_SIZE: usize = std::mem::size_of::<libc::input_event>();

fn modifier(code: u16) -> u8 {
    match code {
        29 | 97 => CTRL,
        42 | 54 => SHIFT,
        56 | 100 => ALT,
        125 | 126 => SUPER,
        _ => 0,
    }
}

fn key_name(code: u16) -> String {
    let row = |first: u16, keys: &str| {
        keys.chars()
            .nth((code - first) as usize)
            .map(String::from)
            .unwrap_or_default()
    };
    match code {
        1 => "Esc".into(),
        2..=11 => row(2, "1234567890"),
        16..=25 => row(16, "QWERTYUIOP"),
        30..=38 => row(30, "ASDFGHJKL"),
        44..=50 => row(44, "ZXCVBNM"),
        59..=68 => format!("F{}", code - 58),
        87 => "F11".into(),
        88 => "F12".into(),
        183..=194 => format!("F{}", code - 170),
        14 => "Backspace".into(),
        15 => "Tab".into(),
        28 => "Enter".into(),
        41 => "`".into(),
        57 => "Space".into(),
        70 => "Scroll Lock".into(),
        99 => "Print Screen".into(),
        102 => "Home".into(),
        103 => "Up".into(),
        104 => "Page Up".into(),
        105 => "Left".into(),
        106 => "Right".into(),
        107 => "End".into(),
        108 => "Down".into(),
        109 => "Page Down".into(),
        110 => "Insert".into(),
        111 => "Delete".into(),
        119 => "Pause".into(),
        _ => format!("Key {code}"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Binding {
    mods: u8,
    code: u16,
}

impl Binding {
    pub fn name(&self) -> String {
        let mut name = String::new();
        for (bit, label) in MOD_NAMES {
            if self.mods & bit != 0 {
                name += label;
                name += "+";
            }
        }
        name + &key_name(self.code)
    }
}

const DEFAULTS: [Binding; 2] = [
    Binding { mods: 0, code: KEY_INSERT },
    Binding { mods: 0, code: KEY_END },
];

struct State {
    /// Indexed like `ACTIONS`.
    bindings: [Binding; 2],
    /// Index of the action waiting for its new key.
    capturing: Option<usize>,
    path: PathBuf,
}

impl State {
    fn bind(&mut self, index: usize, new: Binding) {
        // Already used by the other action? Swap, so both stay reachable.
        if let Some(other) = self.bindings.iter().position(|b| *b == new) {
            self.bindings[other] = self.bindings[index];
        }
        self.bindings[index] = new;
        self.save();
    }

    fn save(&self) {
        let write = || -> io::Result<()> {
            let mut file = File::create(&self.path)?;
            file.write_all(format_bindings(&self.bindings).as_bytes())
        };
        if let Err(e) = write() {
            eprintln!("warning: cannot save {}: {e}", self.path.display());
        }
    }
}

/// One `action modifiers keycode` line per action.
fn format_bindings(bindings: &[Binding; 2]) -> String {
    ACTIONS
        .iter()
        .zip(bindings)
        .map(|((_, id, _), b)| format!("{id} {} {}\n", b.mods, b.code))
        .collect()
}

fn parse_bindings(text: &str) -> [Binding; 2] {
    let mut bindings = DEFAULTS;
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let index = parts
            .next()
            .and_then(|id| ACTIONS.iter().position(|a| a.1 == id));
        let mods = parts.next().and_then(|m| m.parse().ok());
        let code = parts.next().and_then(|c| c.parse().ok());
        if let (Some(i), Some(mods), Some(code)) = (index, mods, code) {
            bindings[i] = Binding { mods, code };
        }
    }
    bindings
}

/// Handle shared between the UI and the keyboard thread.
#[derive(Clone)]
pub struct Hotkeys(Arc<Mutex<State>>);

impl Hotkeys {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn binding(&self, index: usize) -> Binding {
        self.state().bindings[index]
    }

    pub fn capturing(&self) -> Option<usize> {
        self.state().capturing
    }

    /// The next key pressed becomes the binding (Esc cancels).
    pub fn capture(&self, index: Option<usize>) {
        self.state().capturing = index;
    }

    pub fn reset(&self) {
        let mut state = self.state();
        state.bindings = DEFAULTS;
        state.capturing = None;
        state.save();
    }

    /// A key went down with `mods` held. Returns the action to run, if any.
    fn press(&self, mods: u8, code: u16) -> Option<Action> {
        let mut state = self.state();
        if let Some(index) = state.capturing {
            if modifier(code) == 0 {
                state.capturing = None;
                if !(code == KEY_ESC && mods == 0) {
                    state.bind(index, Binding { mods, code });
                }
            }
            return None;
        }
        let pressed = Binding { mods, code };
        let index = state.bindings.iter().position(|b| *b == pressed)?;
        Some(ACTIONS[index].0)
    }
}

/// Open every keyboard not open yet.
fn scan(open: &mut HashMap<PathBuf, File>) {
    let Ok(dir) = fs::read_dir("/dev/input") else {
        return;
    };
    for path in dir.flatten().map(|e| e.path()) {
        let is_event = path
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with("event"));
        if !is_event || open.contains_key(&path) {
            continue;
        }
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path);
        if let Ok(file) = file {
            if is_keyboard(&file) {
                open.insert(path, file);
            }
        }
    }
}

fn is_keyboard(file: &File) -> bool {
    let mut bits = [0u8; 96];
    // EVIOCGBIT(EV_KEY, 96)
    let req: libc::c_ulong = (2 << 30) | (96 << 16) | ((b'E' as libc::c_ulong) << 8) | 0x21;
    if unsafe { libc::ioctl(file.as_raw_fd(), req as _, bits.as_mut_ptr()) } < 0 {
        return false;
    }
    [KEY_A, KEY_INSERT, KEY_END]
        .iter()
        .any(|k| bits[*k as usize / 8] & (1 << (k % 8)) != 0)
}

/// Loads `uid`'s bindings and starts listening. Needs root.
pub fn setup(uid: u32, tx: Sender<Action>) -> Result<Hotkeys> {
    let dir = PathBuf::from("/var/lib/imgui-overlay");
    fs::create_dir_all(&dir).context("creating /var/lib/imgui-overlay")?;
    let path = dir.join(format!("keys-{uid}.conf"));
    let bindings = parse_bindings(&fs::read_to_string(&path).unwrap_or_default());
    let hotkeys = Hotkeys(Arc::new(Mutex::new(State {
        bindings,
        capturing: None,
        path,
    })));

    let mut keyboards = HashMap::new();
    scan(&mut keyboards);
    if keyboards.is_empty() {
        eprintln!("hotkeys: no keyboard found in /dev/input yet");
    }

    let shared = hotkeys.clone();
    thread::spawn(move || {
        let mut last_scan = Instant::now();
        // Modifier keys currently down, per device so unplugging can't leave one stuck.
        let mut held: HashMap<PathBuf, HashSet<u16>> = HashMap::new();
        loop {
            if last_scan.elapsed() >= Duration::from_secs(2) {
                scan(&mut keyboards);
                last_scan = Instant::now();
            }
            let mut fds: Vec<libc::pollfd> = keyboards
                .values()
                .map(|f| libc::pollfd {
                    fd: f.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                })
                .collect();
            unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, 500) };

            let mut gone = Vec::new();
            for (path, file) in keyboards.iter_mut() {
                let mut buf = [0u8; EVENT_SIZE * 32];
                loop {
                    let n = match file.read(&mut buf) {
                        Ok(n) if n > 0 => n,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        _ => {
                            gone.push(path.clone());
                            break;
                        }
                    };
                    for chunk in buf[..n].chunks_exact(EVENT_SIZE) {
                        let ev: libc::input_event =
                            unsafe { std::ptr::read_unaligned(chunk.as_ptr().cast()) };
                        if ev.type_ != EV_KEY {
                            continue;
                        }
                        if modifier(ev.code) != 0 {
                            let keys = held.entry(path.clone()).or_default();
                            if ev.value == 0 {
                                keys.remove(&ev.code);
                            } else {
                                keys.insert(ev.code);
                            }
                        } else if ev.value == 1 {
                            let mods = held
                                .values()
                                .flatten()
                                .fold(0, |m, code| m | modifier(*code));
                            if let Some(action) = shared.press(mods, ev.code) {
                                if tx.send(action).is_err() {
                                    return;
                                }
                            }
                        }
                    }
                }
            }
            for path in gone {
                keyboards.remove(&path);
                held.remove(&path);
            }
        }
    });

    Ok(hotkeys)
}

/// Refuse to start twice for the same user. Keep the returned file open.
pub fn single_instance(uid: u32) -> Result<File> {
    let file = File::create(format!("/run/imgui-overlay-{uid}.lock"))?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        bail!("the overlay is already running");
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hotkeys() -> Hotkeys {
        Hotkeys(Arc::new(Mutex::new(State {
            bindings: DEFAULTS,
            capturing: None,
            path: std::env::temp_dir().join(format!("overlay-test-{:?}", thread::current().id())),
        })))
    }

    #[test]
    fn rebinding_swaps_cancels_and_round_trips() {
        let h = hotkeys();
        assert_eq!(h.press(0, KEY_INSERT), Some(Action::ToggleMenu));
        assert_eq!(h.press(CTRL, KEY_INSERT), None);

        h.capture(Some(0));
        assert_eq!(h.press(0, 29), None); // a lone modifier keeps waiting
        assert_eq!(h.press(CTRL, KEY_A), None);
        assert_eq!(h.binding(0).name(), "Ctrl+A");
        assert_eq!(h.press(CTRL, KEY_A), Some(Action::ToggleMenu));

        h.capture(Some(0));
        h.press(0, KEY_ESC);
        assert_eq!(h.binding(0).name(), "Ctrl+A");

        h.capture(Some(0));
        h.press(0, KEY_END); // taken by Quit: the two swap
        assert_eq!(h.binding(1).name(), "Ctrl+A");

        let saved = h.state().bindings;
        assert_eq!(parse_bindings(&format_bindings(&saved)), saved);
        assert_eq!(parse_bindings("junk\n"), DEFAULTS);
        let _ = fs::remove_file(&h.state().path);
    }
}
