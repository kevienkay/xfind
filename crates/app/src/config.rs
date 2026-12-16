//! One settings file, next to the index.
//!
//! Shared by the desktop settings page and the CLI. Keeping the same file also
//! makes preferences available when the window starts at login.
//!
//! # Why not a TOML crate
//!
//! This is the flat subset of TOML — `key = "value"`, `#` comments, nothing
//! else — because that is all the file holds. A parser for a handful of scalar
//! keys would be a dependency, a build unit and a version to track, in exchange
//! for supporting arrays and tables that nothing reads. If the file ever needs
//! nesting, this is the place to stop hand-rolling and take the crate; the
//! format is deliberately the one that makes that swap a no-op for the user.
//!
//! # Why unknown keys are kept
//!
//! A settings file that silently drops what it does not understand is a
//! settings file that loses a user's comment, their ordering, and the key they
//! misspelled. Everything not recognised is preserved on write and reported on
//! read.
//!
//! # The one key that repeats
//!
//! `exclude` is a list, and a list in a flat file is either a comma-separated
//! value or the same key several times. Paths contain commas — rarely, and
//! exactly never when it is convenient — so `exclude` repeats, one path per
//! line. That makes it the one key `set` appends instead of replacing, which is
//! why the append and clear paths are spelled out rather than inferred.

use std::path::{Path, PathBuf};

/// The file's name inside the database directory.
pub const FILE: &str = "config";

/// Keys this build understands.
const KNOWN: &[&str] = &[
    "hotkey",
    "content-interval",
    "save-interval",
    "exclude",
    "theme",
    "language",
];

/// The interface languages the desktop window knows. Kept here as well as in
/// the UI because a hand-edited `language = zh-TW` has to be accepted or
/// reported as unknown, and silently ignoring it would look exactly like a
/// setting that did not take effect.
pub const LANGUAGES: &[&str] = &[
    "system", "en", "zh", "zh-TW", "ja", "ko", "de", "fr", "es", "pt", "ar",
];

/// Keys that may appear more than once, in order.
const REPEATABLE: &[&str] = &["exclude"];

/// Where the file lives. Inside the database because `--db` already moves the
/// index and a second location would need a second flag.
pub fn path(db: &Path) -> PathBuf {
    db.join(FILE)
}

/// The keys `set` accepts, for the error message and for `config`'s read mode.
pub fn known() -> &'static [&'static str] {
    KNOWN
}

/// Desktop appearance; the engine only preserves the preference.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Appearance {
    #[default]
    System,
    Light,
    Dark,
}

impl Appearance {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "system" => Some(Self::System),
            "light" => Some(Self::Light),
            "dark" => Some(Self::Dark),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Config {
    pub theme: Appearance,
    /// The summoning key, in the syntax `global-hotkey` parses:
    /// `cmd+shift+space`, `ctrl+alt+f`.
    pub hotkey: Option<String>,
    /// Seconds between automatic content passes. Zero turns them off. Overrides
    /// `serve`'s default; an explicit `--content-interval` still wins.
    pub content_interval: Option<u64>,
    /// Seconds between snapshot rewrites. Same precedence.
    pub save_interval: Option<u64>,
    /// Paths whose subtrees are not indexed.
    ///
    /// Prefixes, not globs: `~/work/build` excludes that directory and
    /// everything under it, and nothing else. A glob syntax would be a second
    /// language to document and get wrong; a prefix is what the complaint is
    /// always actually about ("do not index my build output").
    pub exclude: Vec<String>,
    /// Interface language: a code from [`LANGUAGES`], or `system` to follow the
    /// OS locale. Absent means `system`.
    pub language: Option<String>,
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
                "theme" => match Appearance::parse(&value) {
                    Some(theme) => out.theme = theme,
                    None => out.unknown.push(format!("theme={value}")),
                },
                "language" => match LANGUAGES
                    .iter()
                    .find(|lang| lang.eq_ignore_ascii_case(value.trim()))
                {
                    Some(lang) => out.language = Some((*lang).to_string()),
                    None => out.unknown.push(format!("language={value}")),
                },
                "hotkey" => out.hotkey = Some(value),
                // A value that is not a number is reported as unknown rather
                // than silently read as zero: `content-interval = 30s` would
                // otherwise turn the feature off, which is the opposite of what
                // it says.
                "content-interval" => match value.parse() {
                    Ok(n) => out.content_interval = Some(n),
                    Err(_) => out.unknown.push(format!("content-interval={value}")),
                },
                "save-interval" => match value.parse() {
                    Ok(n) => out.save_interval = Some(n),
                    Err(_) => out.unknown.push(format!("save-interval={value}")),
                },
                "exclude" => {
                    let v = value.trim();
                    if !v.is_empty() {
                        out.exclude.push(v.to_string());
                    }
                }
                _ => out.unknown.push(key),
            }
        }
        out
    }

    /// The exclude list, with `~` and relative paths resolved against `home`.
    ///
    /// Expanded here rather than at each use site because there are four of
    /// them (the walk, the catch-up, the live reconciler and the content pass)
    /// and four copies of a tilde rule is four chances to disagree.
    pub fn excludes(&self, home: Option<&Path>) -> Vec<PathBuf> {
        self.exclude
            .iter()
            .filter_map(|raw| expand(raw, home))
            .collect()
    }
}

/// `~/x` and `x` become absolute; anything else is left as written.
///
/// A relative path in a settings file has no meaning — the process that reads
/// it could have any working directory, and the login item's is `/` — so it is
/// taken relative to the home directory, which is the only directory a user
/// means when they type one.
fn expand(raw: &str, home: Option<&Path>) -> Option<PathBuf> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home.map(|h| h.join(rest));
    }
    let p = PathBuf::from(raw);
    // `has_root`, not just `is_absolute`. On Windows `/build` and `\build` have
    // a root and no prefix — `is_absolute()` is false for both — so the strict
    // test joined them onto the home directory and turned a path the user typed
    // with a leading separator into one under their profile. The rule this
    // function promises is "a relative path has no working directory to be
    // relative to", and a rooted path is not relative on any platform.
    if p.is_absolute() || p.has_root() {
        return Some(p);
    }
    home.map(|h| h.join(p))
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
    if key == "theme" && Appearance::parse(value).is_none() {
        return Err("theme must be system, light or dark".into());
    }
    if key == "language"
        && !LANGUAGES
            .iter()
            .any(|lang| lang.eq_ignore_ascii_case(value.trim()))
    {
        return Err(format!("language must be one of: {}", LANGUAGES.join(", ")));
    }
    let path = path(db);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let line = format!("{key} = \"{value}\"");

    // A list key appends. Replacing would make `config exclude a` followed by
    // `config exclude b` leave one entry, which is the one thing a list setting
    // must not do.
    if REPEATABLE.contains(&key.as_str()) {
        let already = entries(&existing)
            .iter()
            .any(|(k, v)| k == &key && v == value);
        if already {
            return Ok(path);
        }
        let mut out = existing;
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&line);
        out.push('\n');
        std::fs::write(&path, out).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        return Ok(path);
    }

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

/// Drop every `exclude` line, leaving the rest of the file as it was.
///
/// Clearing is its own operation because "set exclude to nothing" has no value
/// to write: `exclude = ""` would be a line that parses to no entry and sits in
/// the file looking like a setting.
pub fn clear_excludes(db: &Path) -> Result<PathBuf, String> {
    let path = path(db);
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let mut out = String::with_capacity(existing.len());
    for old in existing.lines() {
        let is_key = old
            .split_once('=')
            .map(|(k, _)| k.trim().eq_ignore_ascii_case("exclude"))
            .unwrap_or(false);
        if is_key {
            continue;
        }
        out.push_str(old);
        out.push('\n');
    }
    std::fs::write(&path, out).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appearance_defaults_and_invalid_values_are_reported() {
        assert_eq!(Config::parse("").theme, Appearance::System);
        for (value, expected) in [
            ("system", Appearance::System),
            ("LIGHT", Appearance::Light),
            ("dark", Appearance::Dark),
        ] {
            let cfg = Config::parse(&format!("theme = {value}"));
            assert_eq!(cfg.theme, expected);
            assert!(cfg.unknown.is_empty());
        }
        let invalid = Config::parse("theme = midnight");
        assert_eq!(invalid.theme, Appearance::System);
        assert_eq!(invalid.unknown, ["theme=midnight"]);
    }

    #[test]
    fn invalid_appearance_does_not_replace_existing_preferences() {
        let db = std::env::temp_dir().join(format!("ff-theme-{}", std::process::id()));
        set(&db, "theme", "light").unwrap();
        assert!(set(&db, "theme", "midnight").is_err());
        assert_eq!(Config::load(&db).theme, Appearance::Light);
        std::fs::remove_dir_all(db).unwrap();
    }

    #[test]
    fn language_codes_are_normalised_and_a_typo_is_reported() {
        let cfg = Config::parse("language = zh-tw\n");
        assert_eq!(cfg.language.as_deref(), Some("zh-TW"));
        assert!(cfg.unknown.is_empty());
        let system = Config::parse("language = system\n");
        assert_eq!(system.language.as_deref(), Some("system"));
        let invalid = Config::parse("language = klingon\n");
        assert_eq!(invalid.language, None);
        assert_eq!(invalid.unknown, ["language=klingon"]);
    }

    #[test]
    fn an_invalid_language_is_refused_before_the_file_is_touched() {
        let dir = std::env::temp_dir().join(format!("ff-config-lang-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(set(&dir, "language", "klingon").is_err());
        assert!(!path(&dir).exists());
        set(&dir, "language", "ja").unwrap();
        assert_eq!(Config::load(&dir).language.as_deref(), Some("ja"));
        std::fs::remove_dir_all(&dir).ok();
    }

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

    #[test]
    fn intervals_are_numbers_and_a_number_with_units_is_not_one() {
        let c = Config::parse("content-interval = 30\nsave-interval = 300\n");
        assert_eq!(c.content_interval, Some(30));
        assert_eq!(c.save_interval, Some(300));
        assert!(c.unknown.is_empty(), "{:?}", c.unknown);

        // `30s` is the shape a person writes. Reading it as zero would turn the
        // feature off while the file says it is on.
        let c = Config::parse("content-interval = 30s\n");
        assert_eq!(c.content_interval, None);
        assert_eq!(c.unknown, vec!["content-interval=30s"]);
    }

    /// The one key that repeats, and the reason it has to: a path can contain
    /// a comma, and a comma-separated list would split it in the wrong place.
    #[test]
    fn exclude_repeats_and_every_line_is_kept_in_order() {
        let c = Config::parse("exclude = \"/a/b\"\nexclude = /c,d\n");
        assert_eq!(c.exclude, vec!["/a/b", "/c,d"]);
        assert!(c.unknown.is_empty(), "{:?}", c.unknown);
    }

    #[test]
    fn setting_an_exclude_appends_instead_of_replacing() {
        let dir = std::env::temp_dir().join(format!("ff-config-ex-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(path(&dir), "# keep me\nhotkey = \"cmd+alt+f\"\n").unwrap();

        set(&dir, "exclude", "/one").unwrap();
        set(&dir, "exclude", "/two").unwrap();
        // Twice the same is once in the file: a duplicate line is a setting the
        // user cannot see the effect of.
        set(&dir, "exclude", "/one").unwrap();

        let text = std::fs::read_to_string(path(&dir)).unwrap();
        assert!(text.starts_with("# keep me\n"), "{text}");
        assert!(text.contains("hotkey"), "{text}");
        assert_eq!(Config::parse(&text).exclude, vec!["/one", "/two"]);

        clear_excludes(&dir).unwrap();
        let text = std::fs::read_to_string(path(&dir)).unwrap();
        assert!(!text.contains("exclude"), "{text}");
        assert!(text.contains("hotkey"), "{text}");
        assert!(text.starts_with("# keep me\n"), "{text}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A relative path in a settings file has no working directory to be
    /// relative to: the login item starts in `/`. `~` and bare names both mean
    /// "under the home directory", which is the only thing a user can mean.
    #[test]
    fn excludes_expand_against_the_home_directory() {
        let c = Config::parse("exclude = ~/build\nexclude = cache\nexclude = /abs/path\n");
        let home = Path::new("/Users/alice");
        assert_eq!(
            c.excludes(Some(home)),
            vec![
                PathBuf::from("/Users/alice/build"),
                PathBuf::from("/Users/alice/cache"),
                PathBuf::from("/abs/path"),
            ]
        );
        // No home, no expansion: the absolute one survives, the others are
        // dropped rather than guessed at.
        assert_eq!(c.excludes(None), vec![PathBuf::from("/abs/path")]);
    }
}
