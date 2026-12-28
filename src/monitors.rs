//! Which monitor(s) the overlay covers. Saved next to the hotkeys, one file per user.

use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Choice {
    /// The compositor picks (usually the active monitor).
    #[default]
    Auto,
    /// One UI spanning every monitor.
    All,
    /// A monitor by connector name, e.g. `DP-1`.
    Output(String),
}

impl Choice {
    fn parse(text: &str) -> Self {
        match text.trim() {
            "" | "auto" => Self::Auto,
            "all" => Self::All,
            other => other
                .strip_prefix("output ")
                .map_or(Self::Auto, |name| Self::Output(name.to_string())),
        }
    }

    fn format(&self) -> String {
        match self {
            Self::Auto => "auto\n".into(),
            Self::All => "all\n".into(),
            Self::Output(name) => format!("output {name}\n"),
        }
    }
}

fn path(uid: u32) -> PathBuf {
    PathBuf::from(format!("/var/lib/imgui-overlay/monitor-{uid}.conf"))
}

pub fn load(uid: u32) -> Choice {
    Choice::parse(&fs::read_to_string(path(uid)).unwrap_or_default())
}

pub fn save(uid: u32, choice: &Choice) {
    if let Err(e) = fs::write(path(uid), choice.format()) {
        eprintln!("warning: cannot save the monitor choice: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choices_round_trip() {
        for choice in [Choice::Auto, Choice::All, Choice::Output("DP-1".into())] {
            assert_eq!(Choice::parse(&choice.format()), choice);
        }
        assert_eq!(Choice::parse("garbage"), Choice::Auto);
    }
}
