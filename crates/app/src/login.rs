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
        path,
        installed,
    }
}

/// What `enable` did.
pub struct Installed {
    /// The entry that was written.
    pub path: PathBuf,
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
    pub load_error: Option<String>,
}

/// Write the entry, replacing whatever was there.
///
/// Replacing rather than merging: the entry is ours, named after us, and a
/// half-merged one from an older build is not worth preserving.
pub fn enable() -> Result<Installed, String> {
    let ui = ui_binary()?;
    let path = entry_path();
    if !cfg!(windows) {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        }
    }
    write_entry(&path, &ui)?;
    let load_error = load(&path).err();
    Ok(Installed { path, load_error })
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

    pub fn write_entry(path: &Path, ui: &Path) -> Result<(), String> {
        // `ProgramArguments` is an array because the UI takes flags; `--hidden`
        // is the first of them and the reason this is not a single `Program`.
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
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>LimitLoadToSessionType</key>
    <string>Aqua</string>
</dict>
</plist>
"#,
            ui = ui.display()
        );
        std::fs::write(path, plist).map_err(|e| format!("cannot write {}: {e}", path.display()))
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

    pub fn is_installed() -> bool {
        entry_path().exists()
    }

    pub fn write_entry(path: &Path, ui: &Path) -> Result<(), String> {
        let desktop = format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Name=fastFind\n\
             Comment=File search at the end of a hotkey\n\
             Exec=\"{}\" --hidden\n\
             Terminal=false\n\
             X-GNOME-Autostart-enabled=true\n",
            ui.display()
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

    pub fn is_installed() -> bool {
        Command::new("reg")
            .args(["query", RUN, "/v", "fastFind"])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    pub fn write_entry(_path: &Path, ui: &Path) -> Result<(), String> {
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
                &format!("\"{}\" --hidden", ui.display()),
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
}

use imp::{entry_path, is_installed, load, read_program, remove_entry, write_entry};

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
        write_entry(&path, Path::new("/opt/fastfind/fastfind-ui")).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();

        assert_eq!(
            read_program(&path).as_deref(),
            Some("/opt/fastfind/fastfind-ui")
        );
        assert!(text.contains("<string>--hidden</string>"), "{text}");
        assert!(text.contains("<key>RunAtLoad</key>"), "{text}");
        // Quit has to be possible.
        assert!(!text.contains("KeepAlive"), "{text}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn the_desktop_file_names_the_ui_and_starts_it_hidden() {
        let dir = std::env::temp_dir().join(format!("ff-login-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("fastfind.desktop");
        write_entry(&path, Path::new("/opt/fastfind/fastfind-ui")).unwrap();
        assert_eq!(
            read_program(&path).as_deref(),
            Some("/opt/fastfind/fastfind-ui")
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("--hidden"), "{text}");
        std::fs::remove_dir_all(&dir).ok();
    }
}
