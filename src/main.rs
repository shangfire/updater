mod defs;
mod update;

use clap::Parser;
use defs::Cli;

#[cfg(windows)]
fn ensure_console() -> std::io::Result<()> {
    use std::fs::OpenOptions;
    use std::os::windows::io::IntoRawHandle;
    use windows_sys::Win32::System::Console::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::{SW_SHOW, ShowWindow};

    // Preserve the terminal (and any redirection) of a command-line caller.
    unsafe {
        if !GetConsoleWindow().is_null() {
            return Ok(());
        }
        // CREATE_NO_WINDOW may still attach a console without a window.
        if GetConsoleCP() != 0 {
            FreeConsole();
        }
        if AllocConsole() == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let window = GetConsoleWindow();
        if !window.is_null() {
            ShowWindow(window, SW_SHOW);
        }
    }

    // STARTF_USESTDHANDLES can leave the GUI caller's null handles in place.
    for (id, name) in [
        (STD_INPUT_HANDLE, "CONIN$"),
        (STD_OUTPUT_HANDLE, "CONOUT$"),
        (STD_ERROR_HANDLE, "CONOUT$"),
    ] {
        let file = OpenOptions::new().read(true).write(true).open(name)?;
        if unsafe { SetStdHandle(id, file.into_raw_handle()) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

fn main() {
    let cli = Cli::parse();

    #[cfg(windows)]
    if !cli.silent && !matches!(cli.command, defs::Commands::Apply(_)) {
        if let Err(err) = ensure_console() {
            eprintln!("Cannot open update console: {err}");
        }
    }

    // All work happens in `update::run` so destructors (e.g. work dir cleanup) run before the process exits
    let code = update::run(cli);
    std::process::exit(code);
}
