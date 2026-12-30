use std::ffi::OsStr;
use std::process::Command;

/// Start a background worker without opening a Windows console. Callers can
/// still redirect its streams to a log or a progress pipe.
pub fn background_command(program: impl AsRef<OsStr>) -> Command {
    let command = Command::new(program);
    #[cfg(windows)]
    let command = {
        use std::os::windows::process::CommandExt;
        use windows::Win32::System::Threading::CREATE_NO_WINDOW;

        let mut command = command;
        command.creation_flags(CREATE_NO_WINDOW.0);
        command
    };
    command
}
