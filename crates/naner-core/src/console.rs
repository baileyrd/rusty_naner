//! Console subsystem management — the port of the C# `ConsoleManager`
//! (`Naner.Infrastructure`), and the subtlest behavior in the codebase
//! (MIGRATION_ANALYSIS §4.1).
//!
//! Both binaries are built with the Windows GUI subsystem
//! (`#![windows_subsystem = "windows"]`), so no console exists at startup.
//! The contract, in order:
//!
//! 1. Decide from `args[0]` whether this invocation produces console output
//!    at all ([`needs_console`] — pure logic, unit-tested on every platform).
//! 2. If stdout is already redirected (pipe or file), **do not attach** — this
//!    is what keeps `naner --export-env | Invoke-Expression` and file
//!    redirection working.
//! 3. Otherwise try `AttachConsole(ATTACH_PARENT_PROCESS)` (launched from a
//!    shell); on success print one leading newline to clear the shell's
//!    prompt line.
//! 4. Otherwise `AllocConsole()` (double-click launch). naner-init's
//!    "Press any key to exit" pause fires **only** in this case.
//! 5. After attach/alloc, make sure the std handles actually point at the
//!    console (re-open `CONOUT$`/`CONIN$` if needed) and enable VT
//!    processing so ANSI colors work.
//!
//! Everything Win32 lives behind `#[cfg(windows)]`; on other platforms
//! [`setup`] is a no-op that reports [`ConsoleState::Inherited`], which keeps
//! the pure-logic tests and the Linux CI leg meaningful.
//!
//! Manual validation matrix for this spike (per MIGRATION_ANALYSIS §4.1, to be
//! run on a real Windows box): launched from a shell, double-clicked, piped
//! (`| more`), and redirected to a file — for both binaries. Add: `naner
//! update`/`naner init` run from an attached shell, through the #81
//! `CREATE_NEW_CONSOLE` relaunch in `bootstrap.rs` — the scenario that
//! exposed stdin never being reopened (`Y`/Enter at the interactive prompt
//! had no effect, no error, in the relaunched console).

/// Environment marker the relaunch in `bootstrap.rs` sets on its child: that
/// process must run on a console of its own, never the parent shell's.
pub const OWN_CONSOLE_ENV: &str = "NANER_OWN_CONSOLE";

/// How this process ended up with (or without) a console.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsoleState {
    /// stdout was already captured (pipe/file); we deliberately left the
    /// console alone so the stream stays clean.
    Redirected,
    /// Attached to the parent process's console (launched from a shell).
    Attached,
    /// Allocated a fresh console (double-click launch). The only state in
    /// which naner-init's exit pause should fire.
    Allocated,
    /// Non-Windows platforms, or Windows when no console work was needed.
    Inherited,
}

impl ConsoleState {
    /// True only for a console we created ourselves — the gate for
    /// naner-init's "Press any key to exit" pause.
    pub fn allocated(self) -> bool {
        matches!(self, ConsoleState::Allocated)
    }
}

/// Port of `ConsoleManager.NeedsConsole`: true when `args[0]` (lowercased)
/// matches one of the exe's console commands. Each binary owns its command
/// list and ORs in its extra conditions (first-run, `--debug`,
/// `--export-env`) exactly as its C# `Main` did.
pub fn arg_needs_console(args: &[String], console_commands: &[&str]) -> bool {
    let Some(first) = args.first() else {
        return false;
    };
    let first = first.to_lowercase();
    console_commands.iter().any(|c| first == c.to_lowercase())
}

/// Prepare the console per the contract above and report how it went.
/// Must be called before anything is written to stdout/stderr.
pub fn setup(needs_console: bool) -> ConsoleState {
    if !needs_console {
        return ConsoleState::Inherited;
    }
    imp::setup()
}

/// Block for a single keypress, without echoing it or requiring Enter --
/// what naner-init's "Press any key to exit..." pause promises. Falls back
/// to a line-buffered `stdin` read (the old behavior) if raw console-mode
/// input can't be set up for any reason, so the pause can never wedge the
/// process waiting on an API that isn't going to answer.
pub fn wait_for_keypress() {
    imp::wait_for_keypress();
}

/// Re-associate stdin, stdout, and stderr with fresh console handles right
/// before an interactive prompt reads/writes them. See
/// `imp::refresh_std_handles` for why. A no-op (returns `true`) off Windows.
pub fn refresh_std_handles() -> bool {
    imp::refresh_std_handles()
}

/// Force this process's console window to the foreground right before an
/// interactive prompt reads from it. Every prior fix for `naner update`'s
/// "Update now?" prompt going unanswered addressed *handle* association
/// (`refresh_std_handles`) or *how* input is read (`read_line_raw`) -- never
/// window focus. A `CREATE_NEW_CONSOLE`-relaunched, GUI-subsystem child
/// (`#![windows_subsystem = "windows"]`) only inherits the right to foreground
/// itself for a short grace period after `CreateProcess` returns; the version
/// check's blocking GitHub API call sits squarely inside that gap, so by the
/// time the prompt actually needs a keystroke, the window can have silently
/// lost eligibility -- it keeps rendering fine (rendering never needed focus)
/// while keystrokes go to whatever window the user is actually looking at.
/// A no-op off Windows.
pub fn force_foreground() {
    imp::force_foreground();
}

/// Explicitly detach this process from whatever console it is attached to
/// (`AttachConsole`'d or `AllocConsole`'d), right before the process exits.
///
/// A GUI-subsystem process (`#![windows_subsystem = "windows"]`) that
/// attached to its parent shell's console is never waited for by that
/// shell -- `cmd.exe`/PowerShell dispatch it and move straight on to their
/// own next prompt, so naner's console I/O and the shell's own prompt
/// redraw are two independent writers on the same shared console with no
/// ordering guarantee between them. Reported live: `naner update`'s final
/// status line landing spliced into the parent shell's next prompt instead
/// of above it. `FreeConsole` cannot make the shell *wait*, but it does
/// give the console back cleanly the instant naner is done with it rather
/// than holding it through whatever teardown the OS does on process exit,
/// which is the documented mitigation for exactly this class of
/// GUI-subsystem/console-owning-shell race. A no-op (and harmless) when
/// there was never anything to detach from (`Redirected`/`Inherited`).
/// Must be the last console operation before the process exits -- nothing
/// after this call can assume a console still exists.
pub fn detach() {
    imp::detach();
}

/// Grant `pid` (a just-spawned child) the right to foreground its own
/// window regardless of how long it takes to get there, reinforcing
/// [`force_foreground`] from the parent side. `SetForegroundWindow` alone
/// still depends on the child having eligibility left when it calls it;
/// this widens that window instead of leaving it to the few-hundred-
/// millisecond default. A no-op off Windows.
pub fn allow_foreground(pid: u32) {
    imp::allow_foreground(pid);
}

/// Read one line via raw console input (`ReadConsoleInputW` against a
/// freshly fetched `STD_INPUT_HANDLE`), echoing each character and handling
/// Backspace/Enter itself -- entirely bypassing `std::io::stdin()`, the same
/// way [`wait_for_keypress`] already does for a single key. `None` means
/// `STD_INPUT_HANDLE` isn't a real console (piped/redirected stdin, where
/// the caller should fall back to a normal `stdin` read) or the read failed
/// outright. Always `None` off Windows.
pub fn read_line_raw() -> Option<String> {
    imp::read_line_raw()
}

/// Write `text` to stdout verbatim, swallowing any write failure instead of
/// letting `print!`/`println!`'s panic-on-error propagate.
///
/// Needed for a GUI-subsystem (`#![windows_subsystem = "windows"]`) binary
/// specifically: PowerShell's native-command handling for a
/// `/SUBSYSTEM:WINDOWS` process does not reliably wait for it before tearing
/// down whatever it redirected stdout to -- confirmed live against
/// `Invoke-Expression (naner --export-env)` (a subexpression capture) and
/// PowerShell's own `>` file redirection, both of which lose the race
/// deterministically (PowerShell/PowerShell#25875 documents the same
/// behavior for `>`). `naner --export-env | Invoke-Expression` (a real pipe,
/// what `setup_shell.rs` actually installs) and bash's `eval "$(...)"` are
/// unaffected -- PowerShell only tears the handle down early for the
/// subexpression/redirection forms, not while it is actively consuming a
/// pipeline stage.
///
/// When that race is lost, the write fails with "The pipe is being closed."
/// (raw OS error 232). Rust's `print!` treats any stdout write failure as
/// fatal and panics; on Unix that path is normally unreachable (rustc resets
/// `SIGPIPE` to its default disposition, so the process dies cleanly via
/// signal before a write error can even surface), but Windows has no such
/// mechanism. There is nothing this process can do about a reader that is
/// already gone, so this exits as cleanly as the Unix default does, instead
/// of crashing with a visible panic over a caller that simply stopped
/// listening.
pub fn write_stdout_best_effort(text: &str) {
    use std::io::Write;
    let _ = std::io::stdout().write_all(text.as_bytes());
}

#[cfg(windows)]
mod imp {
    use super::ConsoleState;
    use std::io::{BufRead, Write};
    use windows_sys::Win32::Foundation::{
        GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TYPE_CHAR, FILE_TYPE_UNKNOWN,
        GetFileType, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AllocConsole, AttachConsole, ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT,
        ENABLE_VIRTUAL_TERMINAL_PROCESSING, FreeConsole, GetConsoleMode, GetConsoleWindow,
        GetStdHandle, INPUT_RECORD, KEY_EVENT, ReadConsoleInputW, STD_ERROR_HANDLE,
        STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleMode, SetStdHandle,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AllowSetForegroundWindow, SetForegroundWindow,
    };

    fn std_handle(which: u32) -> Option<HANDLE> {
        // SAFETY: GetStdHandle has no preconditions; a null/invalid result is
        // handled by the caller.
        let h = unsafe { GetStdHandle(which) };
        if h.is_null() || h == INVALID_HANDLE_VALUE {
            None
        } else {
            Some(h)
        }
    }

    /// Port of the C# `IsStdoutCaptured`: stdout is "captured" when it is a
    /// valid handle to something that is not a console — a pipe, a file, or
    /// `NUL`. No handle at all (GUI launch) is *not* captured.
    pub fn is_stdout_captured() -> bool {
        std_handle(STD_OUTPUT_HANDLE).is_some_and(handle_is_captured)
    }

    /// `NUL` is a character device just like a console, so the file type
    /// alone read `naner update > NUL` (Git Bash's `> /dev/null`) as
    /// interactive: `setup` attached to the parent console and the update
    /// re-opened itself in a new window to prompt, where the piped `y` never
    /// arrived -- the update silently did nothing. A character device is a
    /// console only if it answers `GetConsoleMode`, the same test Rust's
    /// `IsTerminal` (and so the auto-quiet in `strip_quiet`) already uses.
    fn handle_is_captured(h: HANDLE) -> bool {
        // SAFETY: `h` is a live handle; `mode` is a valid out-pointer.
        match unsafe { GetFileType(h) } {
            FILE_TYPE_UNKNOWN => false,
            FILE_TYPE_CHAR => {
                let mut mode = 0u32;
                unsafe { GetConsoleMode(h, &mut mode) == 0 }
            }
            _ => true,
        }
    }

    /// Open `CONOUT$`/`CONIN$` and install it as a std handle. Needed when
    /// the process attached/allocated a console but its std handle slots are
    /// still empty (GUI-subsystem processes get none from the loader) --
    /// which is exactly the state a `CREATE_NEW_CONSOLE`-relaunched child
    /// finds itself in: it already owns the console the parent's
    /// `CreateProcess` call just created, so both `AttachConsole` (already
    /// attached) and `AllocConsole` (already has one) fail with
    /// `ERROR_ACCESS_DENIED`, and `setup()` falls through to
    /// `ConsoleState::Inherited` -- so *this* is the only place stdin ever
    /// gets wired up for that process.
    fn reopen_con(which: u32, device: &str, share_mode: u32) {
        if std_handle(which).is_some() {
            return;
        }
        install_fresh_handle(which, device, share_mode);
    }

    fn reopen_conout(which: u32) {
        reopen_con(which, "CONOUT$", FILE_SHARE_WRITE);
    }

    fn reopen_conin() {
        reopen_con(STD_INPUT_HANDLE, "CONIN$", FILE_SHARE_READ);
    }

    /// Open `device` and install it as `which`'s std handle unconditionally
    /// -- unlike `reopen_con`, even when a handle is already present. Shared
    /// by `reopen_con` (only-if-missing) and `refresh_std_handles` (always).
    /// Returns whether the reopen succeeded, so callers can tell a real
    /// recovery from a silent no-op.
    fn install_fresh_handle(which: u32, device: &str, share_mode: u32) -> bool {
        let name: Vec<u16> = format!("{device}\0").encode_utf16().collect();
        // SAFETY: valid NUL-terminated wide string; null security attrs and
        // template are documented as acceptable; the returned handle is
        // checked before use.
        let h = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                share_mode,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if h != INVALID_HANDLE_VALUE && !h.is_null() {
            // SAFETY: `h` is a live console handle; SetStdHandle just stores it.
            unsafe { SetStdHandle(which, h) };
            true
        } else {
            false
        }
    }

    /// Re-associate stdin, stdout, and stderr with fresh `CONIN$`/`CONOUT$`
    /// handles right before an interactive read, regardless of whether they
    /// already look set. Reported live: `naner update`'s "Update now?"
    /// prompt text stayed visible in the caller's shell while the process
    /// had already exited by the time a key was pressed -- what actually
    /// got typed went to the underlying shell's own prompt instead (visible
    /// as a stray PSReadLine history-search popup), meaning stdin and
    /// stdout were not both associated with the same console session. All
    /// three are refreshed together here, not just input, so a prompt can
    /// never again be legible on one console while listening on another.
    /// Returns whether stdin's reopen succeeded (the one that actually
    /// gates whether the read below can work at all); a failed reopen on
    /// any handle just leaves that handle as it was.
    pub fn refresh_std_handles() -> bool {
        let stdin_ok = install_fresh_handle(STD_INPUT_HANDLE, "CONIN$", FILE_SHARE_READ);
        install_fresh_handle(STD_OUTPUT_HANDLE, "CONOUT$", FILE_SHARE_WRITE);
        install_fresh_handle(STD_ERROR_HANDLE, "CONOUT$", FILE_SHARE_WRITE);
        stdin_ok
    }

    /// Bring this process's own console window to the foreground. See the
    /// public doc comment on why: a `CREATE_NEW_CONSOLE`-relaunched child's
    /// automatic right to foreground itself is time-limited and a blocking
    /// network call can outlast it, silently. `GetConsoleWindow` returning
    /// null (no console, or one not yet wired) and `SetForegroundWindow`
    /// failing (permission already lost) are both left unhandled -- this is
    /// a best-effort nudge on top of the existing handle plumbing, never the
    /// only thing standing between the user and the prompt.
    pub fn force_foreground() {
        // SAFETY: GetConsoleWindow has no preconditions; a null result (no
        // console) is checked before use.
        let hwnd = unsafe { GetConsoleWindow() };
        if !hwnd.is_null() {
            // SAFETY: `hwnd` was just validated as non-null; a failed
            // foreground request is a normal, silently-ignored outcome.
            unsafe {
                SetForegroundWindow(hwnd);
            }
        }
    }

    /// From the parent, right after spawning the `CREATE_NEW_CONSOLE` child:
    /// grant `pid` the right to call `SetForegroundWindow` on demand, not
    /// just in the brief default grace window. `AllowSetForegroundWindow`
    /// itself failing (e.g. this process doesn't hold the foreground lock
    /// either) is left unhandled -- `force_foreground` on the child side
    /// still has its own default eligibility to fall back on.
    pub fn allow_foreground(pid: u32) {
        // SAFETY: AllowSetForegroundWindow has no preconditions beyond a
        // process id; failure is a normal, silently-ignored outcome.
        unsafe {
            AllowSetForegroundWindow(pid);
        }
    }

    /// See the public [`super::detach`] doc comment. `FreeConsole` failing
    /// (nothing attached) is left unhandled -- exactly the harmless no-op
    /// case for `Redirected`/`Inherited` states, which never attached one.
    pub fn detach() {
        // SAFETY: FreeConsole has no preconditions; failure (no console
        // attached) is a normal, silently-ignored outcome.
        unsafe {
            FreeConsole();
        }
    }

    /// Enable VT (ANSI escape) processing so the Phase 1 logger's colors work
    /// on every Windows 10+ console without WinAPI color calls.
    fn enable_vt(which: u32) {
        if let Some(h) = std_handle(which) {
            let mut mode = 0u32;
            // SAFETY: `h` is a live handle; `mode` is a valid out-pointer.
            unsafe {
                if GetConsoleMode(h, &mut mode) != 0 {
                    SetConsoleMode(h, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
                }
            }
        }
    }

    pub fn setup() -> ConsoleState {
        if is_stdout_captured() {
            // Piped/redirected: leave everything alone so the stream is pure.
            return ConsoleState::Redirected;
        }

        // SAFETY: AttachConsole/AllocConsole have no preconditions; failure
        // is reported via the return value and handled here.
        let state = unsafe {
            // The relaunched prompt child (`NANER_OWN_CONSOLE`) must end up on
            // a console of its own. It is a GUI-subsystem exe, so
            // `CREATE_NEW_CONSOLE` gave it none -- and attaching to its
            // parent would join the parent's console, the very shell it was
            // relaunched to get away from (keystrokes race with the shell's
            // line editor). Drop whatever it has and allocate a fresh one.
            if std::env::var_os(super::OWN_CONSOLE_ENV).is_some() {
                FreeConsole();
                if AllocConsole() != 0 {
                    ConsoleState::Allocated
                } else {
                    return ConsoleState::Inherited;
                }
            } else if AttachConsole(ATTACH_PARENT_PROCESS) != 0 {
                ConsoleState::Attached
            } else if AllocConsole() != 0 {
                ConsoleState::Allocated
            } else {
                return ConsoleState::Inherited;
            }
        };

        // The relaunched prompt child is handed its parent's std handles
        // (`Command::spawn` inherits them), and those point at the *shell's*
        // console. `reopen_conout` below keeps a handle that is already
        // present, so without this the prompt text printed into the shell's
        // window while the read waited on the child's own, unseen console:
        // keystrokes went to PowerShell, which answered "k: not recognized".
        // Replace all three with the new console's own.
        if std::env::var_os(super::OWN_CONSOLE_ENV).is_some() {
            refresh_std_handles();
        }
        reopen_conout(STD_OUTPUT_HANDLE);
        reopen_conout(STD_ERROR_HANDLE);
        // The one std handle `reopen_conout` never covered. A
        // `CREATE_NEW_CONSOLE`-relaunched child (bootstrap.rs's #81
        // keystroke-race fix) reliably needs exactly this: it already owns
        // the console `CreateProcess` just made for it, `AllocConsole`
        // succeeds in claiming it, output ends up wired (`GetStdHandle`
        // returns something usable for OUT/ERR), but STD_INPUT_HANDLE stays
        // unset -- so every keystroke the user types vanishes with no error,
        // no race, nothing to see. `reopen_conin` closes that gap the same
        // way the output side has always been closed.
        reopen_conin();
        enable_vt(STD_OUTPUT_HANDLE);
        enable_vt(STD_ERROR_HANDLE);

        if state == ConsoleState::Attached {
            // The parent shell already printed its prompt on the current
            // line; step past it exactly like the C# implementation.
            println!();
        }
        state
    }

    pub fn wait_for_keypress() {
        if !try_read_single_key() {
            let _ = std::io::stdin().lock().read_line(&mut String::new());
        }
    }

    /// Temporarily clear `ENABLE_LINE_INPUT`/`ENABLE_ECHO_INPUT` on CONIN$ and
    /// block on `ReadConsoleInputW` for the first key-down event, restoring
    /// the original mode before returning. `false` means raw mode couldn't be
    /// established or the read failed outright -- the caller falls back to a
    /// line read rather than leaving the console stuck in raw mode.
    fn try_read_single_key() -> bool {
        let Some(h) = std_handle(STD_INPUT_HANDLE) else {
            return false;
        };
        let mut mode = 0u32;
        // SAFETY: `h` is a live handle; `mode` is a valid out-pointer.
        if unsafe { GetConsoleMode(h, &mut mode) } == 0 {
            return false;
        }
        let raw_mode = mode & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT);
        // SAFETY: `h` is a live handle; `raw_mode` is a valid console-mode
        // bitmask.
        if unsafe { SetConsoleMode(h, raw_mode) } == 0 {
            return false;
        }

        let mut record: INPUT_RECORD = unsafe { std::mem::zeroed() };
        let mut read = 0u32;
        let ok = loop {
            // SAFETY: `h` is a live handle; `record`/`read` are valid
            // out-pointers sized for a single-element read.
            if unsafe { ReadConsoleInputW(h, &mut record, 1, &mut read) } == 0 || read == 0 {
                break false;
            }
            // SAFETY: `record.EventType` tags the union as a
            // `KEY_EVENT_RECORD` before `Event.KeyEvent` is read.
            let is_key_down = record.EventType as u32 == KEY_EVENT
                && unsafe { record.Event.KeyEvent.bKeyDown } != 0;
            if is_key_down {
                break true;
            }
        };

        // SAFETY: `h` is a live handle; `mode` is the value `GetConsoleMode`
        // reported before this function changed it.
        unsafe { SetConsoleMode(h, mode) };
        ok
    }

    const VK_RETURN: u16 = 0x0D;
    const VK_BACK: u16 = 0x08;

    /// Reported live: `naner update`'s "Update now?" prompt could still hang
    /// forever inside naner's own relaunched console even after
    /// `refresh_std_handles` -- no warning, no exit, nothing, despite the
    /// console clearly working (its own text kept rendering fine, and a
    /// second `naner.exe` process sat there, confirmed alive, in Task
    /// Manager). `std::io::stdin()`'s buffered line read never saw the
    /// keystrokes even though `try_read_single_key` above, reading the exact
    /// same console through raw `ReadConsoleInputW` against a freshly
    /// fetched handle, has never shown this symptom for "Press any key to
    /// exit" in the identical relaunched-console scenario. This is that same
    /// primitive, generalized to a full line instead of one key.
    pub fn read_line_raw() -> Option<String> {
        let h = std_handle(STD_INPUT_HANDLE)?;
        let mut mode = 0u32;
        // SAFETY: `h` is a live handle; `mode` is a valid out-pointer.
        if unsafe { GetConsoleMode(h, &mut mode) } == 0 {
            return None;
        }
        // Echo is handled by hand below, one character at a time, as each
        // key event arrives.
        let raw_mode = mode & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT);
        // SAFETY: `h` is a live handle; `raw_mode` is a valid console-mode
        // bitmask.
        if unsafe { SetConsoleMode(h, raw_mode) } == 0 {
            return None;
        }

        let mut line = String::new();
        let mut record: INPUT_RECORD = unsafe { std::mem::zeroed() };
        let mut read = 0u32;
        let result = loop {
            // SAFETY: `h` is a live handle; `record`/`read` are valid
            // out-pointers sized for a single-element read.
            if unsafe { ReadConsoleInputW(h, &mut record, 1, &mut read) } == 0 || read == 0 {
                break None;
            }
            // SAFETY: `record.EventType` tags the union as a
            // `KEY_EVENT_RECORD` before `Event.KeyEvent` is read.
            let key_down = record.EventType as u32 == KEY_EVENT
                && unsafe { record.Event.KeyEvent.bKeyDown } != 0;
            if !key_down {
                continue;
            }
            // SAFETY: already confirmed a key-down `KEY_EVENT_RECORD` above.
            let key_event = unsafe { record.Event.KeyEvent };
            match key_event.wVirtualKeyCode {
                VK_RETURN => {
                    print!("\r\n");
                    let _ = std::io::stdout().flush();
                    break Some(());
                }
                VK_BACK => {
                    if line.pop().is_some() {
                        print!("\u{8} \u{8}");
                        let _ = std::io::stdout().flush();
                    }
                }
                _ => {
                    // SAFETY: reading the union's `UnicodeChar` arm on a key
                    // event is always valid.
                    let code_unit = unsafe { key_event.uChar.UnicodeChar };
                    // Printable only: control characters (Tab, Esc, ...)
                    // carry no glyph naner's own echo can render sensibly.
                    if code_unit >= 0x20
                        && let Some(ch) = char::from_u32(code_unit as u32)
                    {
                        line.push(ch);
                        print!("{ch}");
                        let _ = std::io::stdout().flush();
                    }
                }
            }
        };

        // SAFETY: `h` is a live handle; `mode` is the value `GetConsoleMode`
        // reported before this function changed it.
        unsafe { SetConsoleMode(h, mode) };
        result.map(|()| line)
    }

    #[cfg(test)]
    mod tests {
        use std::os::windows::io::AsRawHandle;

        #[test]
        fn nul_and_files_count_as_captured() {
            let nul = std::fs::OpenOptions::new().write(true).open("NUL").unwrap();
            assert!(
                super::handle_is_captured(nul.as_raw_handle()),
                "NUL is a redirect"
            );

            let tmp = tempfile::tempfile().unwrap();
            assert!(super::handle_is_captured(tmp.as_raw_handle()));
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::ConsoleState;
    use std::io::BufRead;

    pub fn read_line_raw() -> Option<String> {
        None
    }

    pub fn setup() -> ConsoleState {
        ConsoleState::Inherited
    }

    pub fn wait_for_keypress() {
        let _ = std::io::stdin().lock().read_line(&mut String::new());
    }

    pub fn refresh_std_handles() -> bool {
        true
    }

    pub fn force_foreground() {}

    pub fn allow_foreground(_pid: u32) {}

    pub fn detach() {}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn first_arg_is_matched_case_insensitively() {
        let commands = ["--version", "-v", "install"];
        assert!(arg_needs_console(&args(&["--version"]), &commands));
        assert!(arg_needs_console(&args(&["INSTALL", "--list"]), &commands));
        assert!(!arg_needs_console(
            &args(&["--profile", "install"]),
            &commands
        ));
        assert!(!arg_needs_console(&args(&[]), &commands));
    }

    #[test]
    fn allocated_gates_the_exit_pause() {
        assert!(ConsoleState::Allocated.allocated());
        assert!(!ConsoleState::Attached.allocated());
        assert!(!ConsoleState::Redirected.allocated());
        assert!(!ConsoleState::Inherited.allocated());
    }
}
