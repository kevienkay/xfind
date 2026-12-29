//! Starting at login, on the three platforms, without a settings window.
//!
//! A launcher summoned by a hotkey has to already be running when the hotkey
//! is pressed. Without this, every reboot means opening a terminal first, which
//! is the one thing a launcher exists to avoid. So: one entry on disk, written
//! by `fastfind login on`, removed by `fastfind login off`.
//!
//! # What is written
//!
//! * **macOS** — `~/Library/LaunchAgents/dev.fastfind.agent.plist`.
//! * **Linux** — `~/.config/autostart/fastfind.desktop`.
//! * **Windows** — the `Run` value under `HKCU`, through `reg.exe`.
//!
//! # Three decisions that are not obvious
//!
//! **It starts the window hidden.** The entry runs the UI with `--hidden`,
//! which opens the window with `show: false` and does not activate the app. A
//! login item that takes focus appears while you are typing your password.
//!
//! **No `KeepAlive`.** It is tempting — a crash would restart the launcher —
//! but it also means ⌘Q cannot quit: the job comes straight back. Quitting has
//! to be a thing the user can do.
//!
//! **`ProcessType=Interactive`.** Without it macOS may put the job in App Nap,
//! and the hotkey thread then fires late or not at all. This is the difference
//! between "it started" and "it works".
//!
//! # What is deliberately not here
//!
//! No menu bar item, so there is nothing to click to turn this off; `login
//! off` is the way. `docs/ROADMAP.md` §5 has that argument.

use std::path::{Path, PathBuf};

/// The reverse-DNS name used for the plist label and the registry value.
pub const LABEL: &str = "dev.fastfind.agent";

/// Whether the session loader has the entry, as opposed to the file being there.
///
/// These are different claims and the difference is the whole reason this type
/// exists. A plist in `~/Library/LaunchAgents` that launchd never bootstrapped
/// looks exactly like one that it did — same file, same bytes, same `status`
/// line — and starts nothing at all. `installed` was answering the easy half.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Loaded {
    /// The loader has the job, and it started a process.
    Running { pid: Option<u32> },
    /// The loader has the job, but nothing is running under it right now.
    Loaded,
    /// The loader was asked and says there is no such job.
    NotLoaded,
    /// The loader could not be asked — no `launchctl`, no access to the
    /// session domain, or a platform whose autostart has no "now" state.
    Unknown(String),
}

impl Loaded {
    /// One line, written for a person, saying what is true and not more.
    pub fn describe(&self) -> String {
        match self {
            Loaded::Running { pid: Some(pid) } => {
                format!("loaded by launchd · running (pid {pid})")
            }
            Loaded::Running { pid: None } => "loaded by launchd · not running".to_string(),
            Loaded::Loaded => "loaded by launchd · not running".to_string(),
            Loaded::NotLoaded => "NOT loaded by launchd — the file is there, no job is".to_string(),
            Loaded::Unknown(why) => format!("could not ask launchd: {why}"),
        }
    }

    /// Whether this is a state that starts nothing at login.
    pub fn is_broken(&self) -> bool {
        matches!(self, Loaded::NotLoaded | Loaded::Loaded)
    }
}

/// What a login entry looks like right now.
pub struct Status {
    /// Where the entry lives, whether or not it exists. On Windows this is a
    /// path that would hold a file if this were a file-based platform; it is
    /// printed so the user knows which platform answered.
    pub path: PathBuf,
    /// The program the entry would run, as recorded in the entry.
    pub program: Option<String>,
    /// Whether the entry is in place.
    pub installed: bool,
    /// Whether the loader actually has it.
    pub loaded: Loaded,
}

impl Status {
    /// Whether the entry names a program that is still there.
    ///
    /// The failure this exists to make visible: a rebuild moves the binary, the
    /// entry stays, and login starts nothing at all. It looks installed.
    pub fn program_exists(&self) -> bool {
        self.program
            .as_ref()
            .map(|p| Path::new(p).exists())
            .unwrap_or(false)
    }
}

/// The UI binary, found next to the CLI that is asking.
///
/// `current_exe` is the CLI; the login entry must run the UI, which is the
/// process that owns the hotkey. Both are installed side by side by `cargo
/// install` and by the release archive, so a sibling lookup is the rule rather
/// than a guess. A missing sibling is reported, not guessed at.
pub fn ui_binary() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot find this binary: {e}"))?;
    let dir = exe
        .parent()
        .ok_or_else(|| "this binary has no parent directory".to_string())?;
    let name = if cfg!(windows) {
        "fastfind-ui.exe"
    } else {
        "fastfind-ui"
    };
    let ui = dir.join(name);
    if !ui.exists() {
        return Err(format!(
            "no {name} next to {} — build it with `cargo build --release -p fastfind-ui`",
            exe.display()
        ));
    }
    Ok(ui)
}

pub fn status() -> Status {
    let path = entry_path();
    let installed = is_installed();
    Status {
        program: if installed { read_program(&path) } else { None },
        loaded: if installed {
            loaded()
        } else {
            Loaded::NotLoaded
        },
        path,
        installed,
    }
}

/// Where the entry lives. Public so callers that only need the path do not pay
/// for a `launchctl` round trip.
pub fn entry() -> PathBuf {
    entry_path()
}

/// The command that loads the entry into a session, for a person to run.
///
/// `None` where the platform has no such command: Linux's autostart file and the
/// Windows `Run` value are read by the session at login and have no "now".
///
/// This exists because "run `fastfind login on`" is the wrong advice once the
/// entry is written and the job is not loaded: `login on` *is* that write, and
/// the bootstrap it attempts is the call that just got refused. Telling someone
/// to run it again is telling them to watch the same failure twice — which is
/// exactly what this tool printed for three rounds.
pub fn load_command() -> Option<String> {
    imp::load_command()
}

/// What `enable` did.
pub struct Installed {
    /// The entry that was written.
    pub path: PathBuf,
    /// The UI the entry names, so a caller can start it directly when the
    /// loader will not take the job in this session.
    pub ui: PathBuf,
    /// Why the entry was not loaded into the current session, if it was not.
    ///
    /// Not an error: the entry is on disk and starts at the next login either
    /// way. It is reported because "it is installed" and "it is running now"
    /// are different claims, and the first must not be printed as the second.
    ///
    /// The failure is easy to produce and its message is not: `launchctl`
    /// answers `5: Input/output error` for a plist that `plutil -lint` accepts,
    /// a binary that runs, and a domain that exists. It was reproduced here
    /// with a two-line plist that runs `/bin/date`, which is why the message is
    /// passed through verbatim rather than summarised — nothing in it is
    /// redundant, and there is nothing better to say.
    ///
    /// The reproduction also ruled out the plist: a two-line entry that runs
    /// `/bin/date` is refused identically, so this is a property of the caller,
    /// not of the entry.
    ///
    /// It is *not* the session type, which is what this comment used to claim.
    /// The shell that fails answers `Aqua` to `launchctl managername`, and is
    /// refused `ps` as well — a restricted process, not a different session. So
    /// the cause is a permission this process does not hold, and launchd does
    /// not say which one: `5: Input/output error` is the whole diagnosis. The
    /// honest thing to do is therefore not to explain it but to hand over the
    /// command (`load_command`) and let `login on` start the UI itself, which
    /// is what `cmd_login` does.
    pub load_error: Option<String>,
}

/// Write the entry, replacing whatever was there.
///
/// Replacing rather than merging: the entry is ours, named after us, and a
/// half-merged one from an older build is not worth preserving.
pub fn enable(db: &Path) -> Result<Installed, String> {
    let ui = ui_binary()?;
    let path = entry_path();
    if !cfg!(windows) {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        }
        // The plist points launchd at this file; launchd will not create the
        // directory, and a missing one turns every diagnostic into nothing.
        if let Some(dir) = log_path().parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        }
    }
    write_entry(&path, &ui, db)?;
    let load_error = load(&path).err();
    Ok(Installed {
        path,
        ui,
        load_error,
    })
}

/// Remove the entry. Returns whether there was one.
pub fn disable() -> Result<bool, String> {
    if !is_installed() {
        return Ok(false);
    }
    remove_entry(&entry_path())
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Where launchd sends the UI's stdout and stderr.
///
/// Without this the entry has nowhere to write, and a UI that dies during
/// startup leaves no trace at all. That is not hypothetical: the entry on this
/// machine pointed at a binary four days older than the index format, and the
/// only evidence was that nothing was running.
pub fn log_path() -> PathBuf {
    home().join(".fastfind/log/agent.log")
}

/// Paths go into an XML document, so the three characters that would end it
/// early have to be escaped. `&` first, or the escapes escape each other.
///
/// macOS only, because it is the only platform whose entry is XML. `test` keeps
/// it compiled everywhere so the escaping itself is still checked.
#[cfg(any(target_os = "macos", test))]
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The macOS command that loads the entry, as a function of its two inputs.
///
/// Split out from `imp::load_command` so that a test can check the string
/// without spawning `id -u`, and that is not tidiness. `Command::output()`
/// forks; fork copies every open file descriptor; a copy keeps an `flock`
/// alive until the child execs. So any test that spawns anything holds every
/// lock in this binary open for the length of a process launch, and the lock
/// tests run in parallel with it. Measured on a 24-thread run: **8 of 8 runs
/// failed** with the spawn in the test, **0 of 8** without it, green at
/// `--test-threads=2`. The failing assertion is always the same shape — "the
/// lock is still busy after it was dropped" — and it is true: for those few
/// milliseconds, it was.
#[cfg(target_os = "macos")]
fn macos_load_command(uid: u32, entry: &Path) -> String {
    format!("launchctl bootstrap gui/{uid} {}", entry.display())
}

// ------------------------------------------------------------- macOS ----

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use std::process::Command;

    pub fn entry_path() -> PathBuf {
        home()
            .join("Library/LaunchAgents")
            .join(format!("{LABEL}.plist"))
    }

    pub fn is_installed() -> bool {
        entry_path().exists()
    }

    pub fn write_entry(path: &Path, ui: &Path, db: &Path) -> Result<(), String> {
        // `ProgramArguments` is an array because the UI takes flags; `--hidden`
        // is the first of them and the reason this is not a single `Program`.
        //
        // `--db` is here so the entry runs the same command `login on` would
        // start by hand. Without it a non-default `--db` produces a login item
        // that silently opens a different index — and the two would look the
        // same in every message this tool prints.
        //
        // `StandardOutPath`/`StandardErrorPath` are not decoration. launchd
        // discards both by default, so a UI that panics while starting leaves
        // no file, no dialog, and no line anywhere — it just does not appear.
        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{ui}</string>
        <string>--hidden</string>
        <string>--db</string>
        <string>{db}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>LimitLoadToSessionType</key>
    <string>Aqua</string>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#,
            ui = xml_escape(&ui.display().to_string()),
            db = xml_escape(&db.display().to_string()),
            log = xml_escape(&log_path().display().to_string())
        );
        std::fs::write(path, plist).map_err(|e| format!("cannot write {}: {e}", path.display()))
    }

    /// Ask launchd whether it has this job, and whether it started anything.
    ///
    /// Two calls on purpose. The first asks the domain, which every session
    /// has; if that fails, the answer to the second would be "not found" for a
    /// reason that has nothing to do with our entry, and reporting that as
    /// "not loaded" would be the same lie in the other direction.
    pub fn loaded() -> Loaded {
        let domain = format!("gui/{}", uid());
        match Command::new("launchctl").args(["print", &domain]).output() {
            Ok(o) if !o.status.success() => {
                let why = String::from_utf8_lossy(&o.stderr);
                return Loaded::Unknown(format!("cannot reach {domain}: {}", why.trim()));
            }
            Err(e) => return Loaded::Unknown(format!("cannot run launchctl: {e}")),
            Ok(_) => {}
        }

        let out = match Command::new("launchctl")
            .args(["print", &format!("{domain}/{LABEL}")])
            .output()
        {
            Ok(o) => o,
            Err(e) => return Loaded::Unknown(format!("cannot run launchctl: {e}")),
        };
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            return Loaded::Running {
                pid: parse_pid(&text),
            };
        }
        let why = String::from_utf8_lossy(&out.stderr);
        // launchd's own words for "no such job in this domain". Anything else
        // (a permissions failure, an I/O error) is a question we did not get
        // an answer to, and is reported as such.
        if why.contains("Could not find service") {
            Loaded::NotLoaded
        } else {
            Loaded::Unknown(why.trim().to_string())
        }
    }

    /// `pid = 4711` appears once in `launchctl print`'s output for a running job.
    fn parse_pid(text: &str) -> Option<u32> {
        let line = text
            .lines()
            .find(|l| l.trim_start().starts_with("pid = "))?;
        line.split('=').nth(1)?.trim().parse().ok()
    }

    pub fn read_program(path: &Path) -> Option<String> {
        let text = std::fs::read_to_string(path).ok()?;
        // The first `<string>` after `ProgramArguments` is the program. Parsing
        // a file we wrote ourselves does not need a plist crate.
        let after = text.split("<key>ProgramArguments</key>").nth(1)?;
        let start = after.find("<string>")? + "<string>".len();
        let end = after[start..].find("</string>")? + start;
        Some(after[start..end].to_string())
    }

    pub fn remove_entry(path: &Path) -> Result<bool, String> {
        let _ = Command::new("launchctl")
            .args(["bootout", &format!("gui/{}/{LABEL}", uid())])
            .output();
        std::fs::remove_file(path).map_err(|e| format!("cannot remove {}: {e}", path.display()))?;
        Ok(true)
    }

    /// The command a person runs in their own session to load the entry.
    ///
    /// Not `fastfind login on`: that writes this same file and then makes this
    /// same call, so it would fail identically. `gui/<uid>` rather than
    /// `user/<uid>` because the entry is limited to the Aqua session.
    pub fn load_command() -> Option<String> {
        Some(macos_load_command(uid(), &entry_path()))
    }

    /// Load the entry into the current session.
    ///
    /// `bootout` first: `bootstrap` fails with "already bootstrapped"
    /// otherwise, and `login on` twice has to be a no-op, not an error. The
    /// second call's failure is the one worth reporting, so it is the one
    /// returned — with launchd's own words.
    pub fn load(path: &Path) -> Result<(), String> {
        let domain = format!("gui/{}", uid());
        let _ = Command::new("launchctl")
            .args(["bootout", &format!("{domain}/{LABEL}")])
            .output();
        let out = Command::new("launchctl")
            .args(["bootstrap", &domain])
            .arg(path)
            .output()
            .map_err(|e| format!("cannot run launchctl: {e}"))?;
        if out.status.success() {
            return Ok(());
        }
        let why = String::from_utf8_lossy(&out.stderr);
        Err(why
            .trim()
            .trim_start_matches("Bootstrap failed: ")
            .to_string())
    }

    fn uid() -> u32 {
        // No libc dependency for one number: `id -u` is on every macOS and
        // answers in a millisecond.
        Command::new("id")
            .arg("-u")
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(501)
    }
}

// ------------------------------------------------------------- Linux ----

#[cfg(all(unix, not(target_os = "macos")))]
mod imp {
    use super::*;

    pub fn entry_path() -> PathBuf {
        home().join(".config/autostart/fastfind.desktop")
    }

    /// Nothing to run: an autostart file is read by the session at login and
    /// has no "load it now". The desktop's own tools (`gtk-launch`) start the
    /// app rather than register the entry, which is a different thing.
    pub fn load_command() -> Option<String> {
        None
    }

    pub fn is_installed() -> bool {
        entry_path().exists()
    }

    pub fn write_entry(path: &Path, ui: &Path, db: &Path) -> Result<(), String> {
        let desktop = format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Name=WingFind\n\
             Name[zh_CN]=飞寻 WingFind\n\
             Name[zh_TW]=飛尋 WingFind\n\
             Icon=wingfind\n\
             Comment=File search at the end of a hotkey\n\
             Exec=\"{}\" --hidden --db \"{}\"\n\
             Terminal=false\n\
             X-GNOME-Autostart-enabled=true\n",
            ui.display(),
            db.display()
        );
        std::fs::write(path, desktop).map_err(|e| format!("cannot write {}: {e}", path.display()))
    }

    pub fn read_program(path: &Path) -> Option<String> {
        let text = std::fs::read_to_string(path).ok()?;
        let line = text.lines().find(|l| l.starts_with("Exec="))?;
        let cmd = line.trim_start_matches("Exec=").trim();
        Some(cmd.trim_start_matches('"').split('"').next()?.to_string())
    }

    pub fn remove_entry(path: &Path) -> Result<bool, String> {
        std::fs::remove_file(path).map_err(|e| format!("cannot remove {}: {e}", path.display()))?;
        Ok(true)
    }

    pub fn load(_path: &Path) -> Result<(), String> {
        Ok(())
    }

    /// An autostart entry is read by the session manager at login. There is no
    /// "is it loaded now" to ask, and inventing one would be a guess.
    pub fn loaded() -> Loaded {
        Loaded::Unknown("autostart is read at the next login; nothing to ask now".to_string())
    }
}

// ----------------------------------------------------------- Windows ----

#[cfg(windows)]
mod imp {
    use super::*;
    use std::process::Command;

    const RUN: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

    pub fn entry_path() -> PathBuf {
        // There is no file. This is where one would be, so `status` can print
        // something; `is_installed` asks the registry instead.
        home().join("AppData/Roaming/fastfind/login.txt")
    }

    /// Nothing to run: the `Run` value is read by Explorer when the user logs
    /// in. There is no "load it now" — starting the UI is the equivalent, and
    /// that is what `login on` already falls back to.
    pub fn load_command() -> Option<String> {
        None
    }

    // Keep the original Run value name so upgrades reuse the same login entry.
    pub fn is_installed() -> bool {
        Command::new("reg")
            .args(["query", RUN, "/v", "fastFind"])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    pub fn write_entry(_path: &Path, ui: &Path, db: &Path) -> Result<(), String> {
        // `reg add` rather than a registry crate: one value, one command, and
        // no new dependency for a feature that runs once per machine.
        let out = Command::new("reg")
            .args([
                "add",
                RUN,
                "/v",
                "fastFind",
                "/t",
                "REG_SZ",
                "/d",
                &format!("\"{}\" --hidden --db \"{}\"", ui.display(), db.display()),
                "/f",
            ])
            .output()
            .map_err(|e| format!("cannot run reg.exe: {e}"))?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        Ok(())
    }

    pub fn read_program(_path: &Path) -> Option<String> {
        let out = Command::new("reg")
            .args(["query", RUN, "/v", "fastFind"])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let line = text.lines().find(|l| l.contains("fastFind"))?;
        let value = line.split("REG_SZ").nth(1)?.trim();
        Some(value.trim_matches('"').split('"').next()?.to_string())
    }

    pub fn remove_entry(_path: &Path) -> Result<bool, String> {
        let out = Command::new("reg")
            .args(["delete", RUN, "/v", "fastFind", "/f"])
            .output()
            .map_err(|e| format!("cannot run reg.exe: {e}"))?;
        Ok(out.status.success())
    }

    pub fn load(_path: &Path) -> Result<(), String> {
        Ok(())
    }

    /// Same as Linux: the `Run` value is read at the next login.
    pub fn loaded() -> Loaded {
        Loaded::Unknown("the Run value is read at the next login; nothing to ask now".to_string())
    }
}

use imp::{entry_path, is_installed, load, loaded, read_program, remove_entry, write_entry};

#[cfg(test)]
mod tests {
    use super::*;

    /// The entry is written by hand, so it is checked by reading it back the
    /// same way `status` does. A template that loses `--hidden` would start the
    /// window in front of the login screen; a template that loses the program
    /// path would start nothing at all.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_plist_names_the_ui_and_starts_it_hidden() {
        let dir = std::env::temp_dir().join(format!("ff-login-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.plist");
        write_entry(
            &path,
            Path::new("/opt/fastfind/fastfind-ui"),
            Path::new("/opt/fastfind/db"),
        )
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();

        assert_eq!(
            read_program(&path).as_deref(),
            Some("/opt/fastfind/fastfind-ui")
        );
        assert!(text.contains("<string>--hidden</string>"), "{text}");
        // The entry has to run the same command `login on` starts by hand.
        assert!(text.contains("<string>--db</string>"), "{text}");
        assert!(text.contains("/opt/fastfind/db"), "{text}");
        assert!(text.contains("<key>RunAtLoad</key>"), "{text}");
        // Quit has to be possible.
        assert!(!text.contains("KeepAlive"), "{text}");
        // Without these, a UI that dies while starting leaves nothing behind.
        assert!(text.contains("<key>StandardErrorPath</key>"), "{text}");
        assert!(text.contains("agent.log"), "{text}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A path is not a safe XML string, and a login entry that fails to parse
    /// is a login entry that starts nothing — silently, because it is launchd
    /// that does the parsing.
    #[test]
    fn a_path_with_xml_syntax_in_it_cannot_end_the_plist_early() {
        assert_eq!(xml_escape("/a & b/<c>"), "/a &amp; b/&lt;c&gt;");
        // `&` first, or the escape's own `&` gets escaped again.
        assert_eq!(xml_escape("&lt;"), "&amp;lt;");
    }

    /// The command this tool prints has to be one a person can paste, and it
    /// must name both halves launchd needs: the domain and the entry.
    ///
    /// Takes the uid rather than calling `load_command()`: see
    /// `macos_load_command` for why spawning anything in this binary is not a
    /// detail.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_load_command_names_the_entry_and_the_session_domain() {
        let entry = Path::new("/Users/a/Library/LaunchAgents/dev.fastfind.agent.plist");
        assert_eq!(
            macos_load_command(501, entry),
            "launchctl bootstrap gui/501 /Users/a/Library/LaunchAgents/dev.fastfind.agent.plist"
        );
    }

    /// Where the session reads the entry at login and offers no "now", there is
    /// nothing to print — and printing `login on` again would be the advice
    /// that cannot work.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn there_is_no_load_command_where_login_is_the_only_way() {
        assert_eq!(load_command(), None);
    }

    /// The distinction this type exists for: the file is there, the job is not.
    #[test]
    fn not_loaded_says_so_instead_of_looking_installed() {
        assert!(Loaded::NotLoaded.is_broken());
        assert!(Loaded::Loaded.is_broken());
        assert!(!Loaded::Running { pid: Some(7) }.is_broken());
        assert!(Loaded::NotLoaded.describe().contains("NOT loaded"));
        assert!(Loaded::Running { pid: Some(4711) }
            .describe()
            .contains("4711"));
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn the_desktop_file_names_the_ui_and_starts_it_hidden() {
        let dir = std::env::temp_dir().join(format!("ff-login-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("fastfind.desktop");
        write_entry(
            &path,
            Path::new("/opt/fastfind/fastfind-ui"),
            Path::new("/opt/fastfind/db"),
        )
        .unwrap();
        assert_eq!(
            read_program(&path).as_deref(),
            Some("/opt/fastfind/fastfind-ui")
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("--hidden"), "{text}");
        assert!(text.contains("--db"), "{text}");
        std::fs::remove_dir_all(&dir).ok();
    }
}
