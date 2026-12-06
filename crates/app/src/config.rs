//! One settings file, next to the index.
//!
//! # Why a file and not a window
//!
//! There is one setting worth changing (the summoning key) and a launcher that
//! opens a settings window to change it has already failed at being a launcher.
//! A file is also the only form that survives being installed as a login item:
//! the entry runs `fastfind-ui --hidden` with no arguments, so anything that
//! must differ per user has to come from disk.
//!
//! # Why not a TOML crate
//!
//! This is the flat subset of TOML — `key = "value"`, `#` comments, nothing
//! else — because that is all the file holds. A parser for one string key would
//! be a dependency, a build unit and a version to track, in exchange for
//! supporting arrays and tables that nothing reads. If the file ever needs
//! nesting, this is the place to stop hand-rolling and take the crate; the
//! format is deliberately the one that makes that swap a no-op for the user.
//!
//! # Why unknown keys are kept
//!
//! A settings file that silently drops what it does not understand is a
//! settings file that loses a user's comment, their ordering, and the key they
//! misspelled. Everything not recognised is preserved on write and reported on
//! read.

use std::path::{Path, PathBuf};

/// The file's name inside the database directory.
pub const FILE: &str = "config";

/// Keys this build understands.
const KNOWN: &[&str] = &["hotkey"];

/// Where the file lives. Inside the database because `--db` already moves the
/// index and a second location would need a second flag.
pub fn path(db: &Path) -> PathBuf {
    db.join(FILE)
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Config {
    /// The summoning key, in the syntax `global-hotkey` parses:
    /// `cmd+shift+space`, `ctrl+alt+f`.
    pub hotkey: Option<String>,
    /// Keys that were in the file but are not settings this build has.
    ///
    /// Reported rather than ignored: `hotky = "..."` is a typo that otherwise
    /// looks exactly like a setting that did not take effect.
    pub unknown: Vec<String>,
}

impl Config {
    pub fn load(db: &Path) -> Self {
        let text = match std::fs::read_to_string(path(db)) {
            Ok(t) => t,
            Err(_) => return Self::default(),
        };
        Self::parse(&text)
    }

    pub fn parse(text: &str) -> Self {
        let mut out = Self::default();
        for (key, value) in entries(text) {
            match key.as_str() {
                "hotkey" => out.hotkey = Some(value),
                _ => out.unknown.push(key),
            }
        }
        out
    }
}

/// Every `key = value` pair in `text`, in file order.
///
/// Quotes are optional, so `hotkey = cmd+shift+space` works as well as the
/// quoted form — the value never contains a `#` or a newline, and requiring
/// quotes would only create a way to get it wrong.
fn entries(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();
        let value = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .unwrap_or(value);
        if key.is_empty() {
            continue;
        }
        out.push((key, value.to_string()));
    }
    out
}

/// Set one key, keeping every other line of the file as it was.
///
/// Returns the path written. Rewriting in place rather than regenerating is
/// what makes a hand-edited file safe to change from the command line: the
/// comments stay where they were put.
pub fn set(db: &Path, key: &str, value: &str) -> Result<PathBuf, String> {
    let key = key.trim().to_ascii_lowercase();
    if !KNOWN.contains(&key.as_str()) {
        return Err(format!(
            "unknown setting {key:?} (known: {})",
            KNOWN.join(", ")
        ));
    }
    let path = path(db);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let line = format!("{key} = \"{value}\"");

    let mut out = String::with_capacity(existing.len() + line.len() + 1);
    let mut replaced = false;
    for old in existing.lines() {
        let is_key = old
            .split_once('=')
            .map(|(k, _)| k.trim().eq_ignore_ascii_case(&key))
            .unwrap_or(false);
        if is_key {
            if !replaced {
                out.push_str(&line);
                out.push('\n');
                replaced = true;
            }
            // A second line for the same key is dropped: two values for one
            // setting is a file that disagrees with itself.
            continue;
        }
        out.push_str(old);
        out.push('\n');
    }
    if !replaced {
        out.push_str(&line);
        out.push('\n');
    }
    std::fs::write(&path, out).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comments_and_blank_lines_are_not_settings() {
        let c = Config::parse("# a comment\n\nhotkey = \"cmd+alt+f\"\n");
        assert_eq!(c.hotkey.as_deref(), Some("cmd+alt+f"));
        assert!(c.unknown.is_empty());
    }

    #[test]
    fn quotes_are_optional_and_whitespace_is_not_significant() {
        for text in ["hotkey=cmd+alt+f", "  hotkey   =   cmd+alt+f  "] {
            assert_eq!(
                Config::parse(text).hotkey.as_deref(),
                Some("cmd+alt+f"),
                "{text:?}"
            );
        }
    }

    #[test]
    fn a_misspelled_key_is_reported_rather_than_dropped() {
        let c = Config::parse("hotky = \"cmd+alt+f\"\n");
        assert_eq!(c.hotkey, None);
        assert_eq!(c.unknown, vec!["hotky"]);
    }

    /// The file is hand-editable, so writing it from the CLI must not eat the
    /// parts a person put there.
    #[test]
    fn setting_a_key_keeps_the_comments_and_the_other_keys() {
        let dir = std::env::temp_dir().join(format!("ff-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = path(&dir);
        std::fs::write(&path, "# mine\nhotkey = \"cmd+alt+f\"\nother = 1\n").unwrap();

        set(&dir, "hotkey", "ctrl+shift+k").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, "# mine\nhotkey = \"ctrl+shift+k\"\nother = 1\n");

        // And once more, to prove a second set replaces rather than appends.
        set(&dir, "hotkey", "ctrl+shift+j").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.matches("hotkey").count(), 1, "{text}");
        assert!(text.contains("ctrl+shift+j"), "{text}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_unknown_setting_is_refused_before_the_file_is_touched() {
        let dir = std::env::temp_dir().join(format!("ff-config-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(set(&dir, "hotky", "x").is_err());
        assert!(!path(&dir).exists());
        std::fs::remove_dir_all(&dir).ok();
    }
}
