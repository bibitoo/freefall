//! `open "name"` under `--allow-any`: resolve an app name to an executable or
//! a Start Menu shortcut and start it.
//!
//! Resolution ladder, exact/known names first:
//! 1. built-in apps `launch_for` already starts from the Windows folder
//!    (Notepad, Calculator, Settings, File Explorer);
//! 2. an absolute path to an `.exe` or `.lnk` that exists;
//! 3. the App Paths registry keys (HKLM, HKLM 32-bit view, HKCU);
//! 4. `%SystemRoot%\System32`, `%SystemRoot%`, `%LOCALAPPDATA%\Microsoft\WindowsApps`
//!    (app execution aliases such as `wt.exe`, `code.exe`) and the absolute
//!    directories on PATH;
//! 5. Start Menu shortcuts (`%APPDATA%` and `%ProgramData%`): by shortcut
//!    name, then by the executable the shortcut points at (so a localized
//!    shortcut name such as "微信" still answers `open "WeChat"`).
//!
//! Blocked apps (`--block-app`) are refused before resolving and again by the
//! resolved program's executable stem, so neither an alias ("任务管理器"),
//! a path (`C:\Windows\System32\taskmgr.exe`) nor a shortcut to a blocked
//! program gets past the list. Nothing here opens URLs or documents.

use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use freefall_client_core::backend::{Launcher, Opened};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, IPersistFile, STGM_READ};
use windows::Win32::System::Registry::{HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Shell::{IShellLinkW, SEE_MASK_FLAG_NO_UI, SHELLEXECUTEINFOW, ShellExecuteExW, ShellLink};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, BringWindowToTop, GetForegroundWindow, GetWindowThreadProcessId, SW_RESTORE, SW_SHOW,
    SW_SHOWNORMAL, SetForegroundWindow, ShowWindowAsync,
};
use windows::core::{Interface, PCWSTR};

use super::spawn_alone;
use crate::apps;
use crate::launch::{self, Launch};
use crate::winlist;

/// How long `open` waits for the app's window to show before answering: a
/// window that appears sooner answers sooner, and an app that never shows
/// one (a background helper, or a slow first start) still counts as opened.
const SHOW_WAIT: Duration = Duration::from_millis(2500);
const SHOW_POLL: Duration = Duration::from_millis(100);
/// Bounds for the Start Menu walk and the target-name pass over shortcuts.
const MAX_SHORTCUTS: usize = 2000;
const MAX_TARGET_PARSES: usize = 400;

/// Diagnostics for the open path: when `FREEFALL_OPEN_DEBUG` is set, append
/// one timestamped line per step to the file it names. Temporary.
fn dbg_log(msg: &str) {
    if let Some(path) = std::env::var_os("FREEFALL_OPEN_DEBUG") {
        use std::io::Write as _;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let _ = writeln!(f, "[{stamp}] [pid {}] {msg}", std::process::id());
        }
    }
}

/// Starts apps by name for the `--allow-any` session.
pub struct WinLauncher {
    blocked: Vec<String>,
    windows_dir: PathBuf,
}

impl WinLauncher {
    pub fn new(blocked: Vec<String>, windows_dir: PathBuf) -> WinLauncher {
        // Shortcut targets are read through COM; harmless when already set up.
        let _ = super::init();
        WinLauncher { blocked, windows_dir }
    }
}

impl Launcher for WinLauncher {
    fn open(&mut self, target: &str) -> Result<Opened, String> {
        let name = target.trim();
        if name.is_empty() {
            return Err("open_not_found".into());
        }
        if let Some(stem) = apps::blocked_name(name, &self.blocked) {
            return Err(format!("blocked_app: {stem}.exe"));
        }
        let resolved = match self.resolve(name) {
            Ok(r) => r,
            Err(e) => {
                dbg_log(&format!("open {name:?}: resolve failed: {e}"));
                return Err(e);
            }
        };
        dbg_log(&format!(
            "open {name:?}: resolved program={:?} stems={:?}",
            resolved.program, resolved.stems
        ));
        // Check what was actually resolved too: a shortcut named "Notes" may
        // point at a blocked program, and a path carries its own file name.
        if let Some(stem) = resolved
            .stems
            .iter()
            .find(|stem| self.blocked.iter().any(|b| apps::stem_of(b) == **stem))
        {
            return Err(format!("blocked_app: {stem}.exe"));
        }
        // Already running with a window? Bring the existing window forward
        // instead of starting a second instance: repeated `open` requests
        // must not pile up processes (Private mode answers `already-open`
        // the same way). A leftover process without a window — a Store app
        // stays suspended long after its window closed — cannot be brought
        // forward, so fall through and start it for real.
        let names: Vec<&str> = [resolved.display.as_str(), name].to_vec();
        let running = resolved.stems.iter().any(|stem| super::find_target(stem).is_ok());
        let brought = running && bring_to_front(&resolved.stems, &names);
        dbg_log(&format!("open {name:?}: running={running} brought_to_front={brought}"));
        if brought {
            return Ok(Opened {
                kind: "app",
                app: Some(resolved.display),
            });
        }
        if let Err(e) = self.start(&resolved.program) {
            dbg_log(&format!("open {name:?}: start failed: {e}"));
            return Err(e);
        }
        if matches!(resolved.program, Program::Exe { .. }) && !resolved.stems.is_empty() {
            wait_for_window(&resolved.stems, SHOW_WAIT);
        }
        // The user asked for this app by name; a window that stays behind the
        // front windows reads as "nothing opened".
        let shown = bring_to_front(&resolved.stems, &names);
        dbg_log(&format!("open {name:?}: started, window shown={shown}"));
        Ok(Opened {
            kind: "app",
            app: Some(resolved.display),
        })
    }
}

/// One resolved app: how to start it, its display name and the executable
/// stems its window may belong to.
#[derive(Debug)]
struct Resolved {
    program: Program,
    display: String,
    stems: Vec<String>,
}

#[derive(Debug)]
enum Program {
    Exe {
        program: PathBuf,
        /// A raw Windows command line (from a shortcut), passed unparsed.
        raw_args: Option<String>,
        cwd: Option<PathBuf>,
    },
    /// A Start Menu shortcut whose target is not an executable we can start
    /// directly (a Store app, an advertised shortcut): handed to the shell.
    Shortcut(PathBuf),
}

impl WinLauncher {
    fn resolve(&self, name: &str) -> Result<Resolved, String> {
        let norm = apps::normalize(name);
        let alias = apps::known_stem(name);
        let raw_stem = apps::stem_of(name);

        // 1. Built-in apps launched from the Windows folder by full path.
        for stem in [alias, Some(raw_stem.as_str())].into_iter().flatten() {
            if let Some(l) = launch::launch_for(stem, &self.windows_dir) {
                return Ok(resolved_launch(l, stem));
            }
        }

        // 2. An absolute path to an executable or a shortcut.
        let path = Path::new(name.trim().trim_matches(|c| c == '"' || c == '\''));
        if path.is_absolute() && path.is_file() {
            match ext_lower(path).as_deref() {
                Some("exe") => return Ok(resolved_exe(path.to_path_buf(), None, None)),
                Some("lnk") => return Ok(resolved_shortcut(path)),
                _ => {}
            }
        }

        // Candidate executable file names: the name as written, and the
        // built-in alias stem when the everyday name maps to one.
        let mut exe_names: Vec<String> = Vec::new();
        let mut push_name = |n: &str| {
            if !n.is_empty() {
                let exe = if n.ends_with(".exe") {
                    n.to_string()
                } else {
                    format!("{n}.exe")
                };
                if !exe_names.iter().any(|e| e.eq_ignore_ascii_case(&exe)) {
                    exe_names.push(exe);
                }
            }
        };
        push_name(&norm);
        if let Some(stem) = alias {
            push_name(stem);
        }

        // 3. App Paths: what installed apps register for exactly this name.
        for exe in &exe_names {
            if let Some(path) = app_path(exe) {
                return Ok(resolved_exe(path, None, None));
            }
        }

        // 4. Windows folders, app execution aliases and absolute PATH dirs.
        let mut dirs: Vec<PathBuf> = vec![self.windows_dir.join("System32"), self.windows_dir.clone()];
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            dirs.push(PathBuf::from(local).join(r"Microsoft\WindowsApps"));
        }
        if let Some(path_var) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path_var) {
                // Never the current directory: only absolute PATH entries.
                if dir.is_absolute() {
                    dirs.push(dir);
                }
            }
        }
        for exe in &exe_names {
            for dir in &dirs {
                let candidate = dir.join(exe);
                if candidate.is_file() {
                    return Ok(resolved_exe(candidate, None, None));
                }
            }
        }

        // 5. Start Menu shortcuts, by name first.
        let shortcuts = start_menu_shortcuts();
        if let Some((best, _)) = apps::best_shortcut(name, shortcuts.iter().map(|(n, _)| n.as_str()))
            && let Some((_, path)) = shortcuts.iter().find(|(n, _)| *n == best)
        {
            return Ok(resolved_shortcut(path));
        }
        // Then by the executable a shortcut points at: "微信.lnk" answers
        // `open "WeChat"` through its target WeChat.exe.
        let want = if norm.is_empty() {
            raw_stem.clone()
        } else {
            norm.clone()
        };
        for (_, path) in shortcuts.iter().take(MAX_TARGET_PARSES) {
            let Some((target, _, _)) = lnk_target(path) else {
                continue;
            };
            if ext_lower(&target).as_deref() == Some("exe") {
                let stem = apps::stem_of(&target.to_string_lossy());
                if stem == want || alias.is_some_and(|a| a == stem) {
                    return Ok(resolved_shortcut(path));
                }
            }
        }

        Err("open_not_found".into())
    }

    fn start(&self, program: &Program) -> Result<(), String> {
        match program {
            Program::Exe {
                program,
                raw_args,
                cwd,
            } => {
                // A packaged app's System32 stub (notepad, calc) must not be
                // started detached: the stub hands off to the packaged exe,
                // and the packaged app then never creates a window. Ask the
                // running shell to activate the app instead.
                let stem = apps::stem_of(&program.to_string_lossy());
                if let Some(aumid) = packaged_aumid(&stem) {
                    dbg_log(&format!("start {stem}: packaged, aumid={aumid}"));
                    match activate_through_shell(aumid, &self.windows_dir) {
                        Ok(()) => {
                            dbg_log(&format!("start {stem}: shell activate ok"));
                            return Ok(());
                        }
                        Err(e) => dbg_log(&format!("start {stem}: shell activate failed: {e}")),
                    }
                }
                match spawn_exe(program, raw_args.as_deref(), cwd.as_deref(), &self.windows_dir) {
                    Ok(()) => {
                        dbg_log(&format!("start {stem}: spawn ok"));
                        Ok(())
                    }
                    Err(e) => {
                        dbg_log(&format!("start {stem}: spawn failed: {e}"));
                        Err(e)
                    }
                }
            }
            Program::Shortcut(path) => shell_open_shortcut(path),
        }
    }
}

/// `--private`'s find_or_open start step: the same packaged-app activation
/// first, every other program through `launch::start`.
pub fn start_launch(launch: &Launch, windows_dir: &Path) -> Result<(), String> {
    let stem = apps::stem_of(&launch.program.to_string_lossy());
    if let Some(aumid) = packaged_aumid(&stem)
        && activate_through_shell(aumid, windows_dir).is_ok()
    {
        return Ok(());
    }
    launch::start(launch, windows_dir, spawn_alone)
}

/// Packaged apps whose System32 handoff stub cannot be started detached: the
/// stub spawns the packaged exe with a session token, and the packaged app
/// then never creates a window (no title, an empty shell frame). Keyed by the
/// stub's executable stem.
const UWP_ACTIVATIONS: &[(&str, &str)] = &[
    ("notepad", "Microsoft.WindowsNotepad_8wekyb3d8bbwe!App"),
    ("calc", "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"),
];

fn packaged_aumid(stem: &str) -> Option<&'static str> {
    UWP_ACTIVATIONS.iter().find(|(s, _)| *s == stem).map(|(_, a)| *a)
}

/// Activate a packaged app by asking the running shell to do it: explorer
/// performs the activation in its own context, which reliably creates the
/// window. Activating from this process (the COM activation manager reports
/// success) or starting the stub detached both leave a windowless packaged
/// process behind, so the shell is the only path that works here. Explorer
/// answers the request without waiting for the app, so Ok means "asked".
///
/// The spawned explorer must NOT stay inside this process's job object when
/// one exists (a headless client under a sandbox job): an explorer inside the
/// job cannot complete the shell activation and the request silently does
/// nothing. So: breakaway first, then a direct shell execute, then a plain
/// spawn as the last resort.
fn activate_through_shell(aumid: &str, windows_dir: &Path) -> Result<(), String> {
    let arg = format!(r"shell:AppsFolder\{aumid}");
    // 1. Ask the running shell directly (COM into the shell process, which
    //    lives outside any job this client may be trapped in).
    match shell_open_path(&arg) {
        Ok(()) => {
            dbg_log(&format!("activate {aumid}: shell execute ok"));
            return Ok(());
        }
        Err(e) => dbg_log(&format!("activate {aumid}: shell execute failed: {e}")),
    }
    // 2. Explorer with breakaway, so it runs outside this process's job.
    let mut cmd = Command::new(windows_dir.join("explorer.exe"));
    cmd.raw_arg(arg.clone());
    cmd.creation_flags(CREATE_BREAKAWAY_FROM_JOB);
    match spawn_alone(&mut cmd) {
        Ok(_) => {
            dbg_log(&format!("activate {aumid}: explorer breakaway ok"));
            return Ok(());
        }
        Err(e) => dbg_log(&format!("activate {aumid}: explorer breakaway failed: {e}")),
    }
    // 3. Plain explorer spawn as the last resort.
    let mut cmd = Command::new(windows_dir.join("explorer.exe"));
    cmd.raw_arg(arg);
    spawn_alone(&mut cmd)
        .map(|_| ())
        .map_err(|e| format!("open_failed: shell activate: {e}"))
}

/// ShellExecuteExW on a raw path or shell: item, no UI prompts.
fn shell_open_path(path: &str) -> Result<(), String> {
    let verb = to_wide(std::ffi::OsStr::new("open"));
    let file = to_wide(std::ffi::OsStr::new(path));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_FLAG_NO_UI,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    // SAFETY: `info` is a valid SHELLEXECUTEINFOW for the call; the strings
    // it points at outlive it.
    unsafe { ShellExecuteExW(&mut info) }.map_err(|e| format!("open_failed: {e}"))
}

fn resolved_launch(l: Launch, stem: &str) -> Resolved {
    let mut stems = vec![stem.to_string()];
    stems.extend(l.also.iter().map(|s| s.to_string()));
    Resolved {
        program: Program::Exe {
            program: l.program,
            raw_args: (!l.args.is_empty()).then(|| l.args.join(" ")),
            cwd: None,
        },
        display: l.shown.to_string(),
        stems,
    }
}

fn resolved_exe(path: PathBuf, raw_args: Option<String>, cwd: Option<PathBuf>) -> Resolved {
    let stem = apps::stem_of(&path.to_string_lossy());
    let display = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| stem.clone());
    Resolved {
        program: Program::Exe { program: path, raw_args, cwd },
        display,
        stems: vec![stem],
    }
}

fn resolved_shortcut(path: &Path) -> Resolved {
    let display = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut stems = Vec::new();
    if !display.is_empty() {
        stems.push(apps::stem_of(&display));
    }
    if let Some((target, args, cwd)) = lnk_target(path)
        && ext_lower(&target).as_deref() == Some("exe")
        && target.is_file()
    {
        let stem = apps::stem_of(&target.to_string_lossy());
        if !stems.contains(&stem) {
            stems.push(stem);
        }
        return Resolved {
            program: Program::Exe {
                program: target,
                raw_args: (!args.trim().is_empty()).then_some(args),
                cwd,
            },
            display,
            stems,
        };
    }
    // A Store app or a shortcut whose target is not a plain executable: the
    // shell knows how to start it.
    Resolved {
        program: Program::Shortcut(path.to_path_buf()),
        display,
        stems,
    }
}

fn ext_lower(path: &Path) -> Option<String> {
    path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase())
}

/// Run an executable detached, from the Windows folder (or the shortcut's
/// working directory), with no console handles and with the model keys and
/// owner tokens removed from its environment, as `launch::start` does.
///
/// The spawn asks for a breakaway from any job object first: a client that a
/// supervisor runs inside a restricted job produces GUI children that die
/// before their window shows (a packaged Notepad's handoff exits at once).
/// A job that forbids breakaway fails the spawn with access denied, and the
/// app starts inside the job instead — the plain case never notices.
fn spawn_exe(program: &Path, raw_args: Option<&str>, cwd: Option<&Path>, windows_dir: &Path) -> Result<(), String> {
    let build = || {
        let mut cmd = Command::new(program);
        if let Some(args) = raw_args.filter(|a| !a.trim().is_empty()) {
            cmd.raw_arg(args);
        }
        cmd.current_dir(cwd.filter(|d| d.is_dir()).unwrap_or(windows_dir))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for (key, _) in std::env::vars_os() {
            let k = key.to_string_lossy().to_uppercase();
            if k.ends_with("_API_KEY") || k.starts_with("FREEFALL_OWNER_") {
                cmd.env_remove(&key);
            }
        }
        cmd
    };
    let mut cmd = build();
    cmd.creation_flags(CREATE_BREAKAWAY_FROM_JOB);
    match spawn_alone(&mut cmd) {
        // Grant the new process the right to take the foreground: this client
        // is a background process, and Windows only lets a process started by
        // (or granted by) the foreground process come to the front.
        Ok(pid) => {
            unsafe {
                let _ = AllowSetForegroundWindow(pid);
            }
            return Ok(());
        }
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {}
        Err(e) => return Err(format!("open_failed: {}: {e}", program.display())),
    }
    let mut cmd = build();
    let pid = spawn_alone(&mut cmd).map_err(|e| format!("open_failed: {}: {e}", program.display()))?;
    unsafe {
        let _ = AllowSetForegroundWindow(pid);
    }
    Ok(())
}

/// `CREATE_BREAKAWAY_FROM_JOB`: the child leaves the creating process's job
/// object, when the job allows breakaway.
const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;

/// Start a Start Menu shortcut through the shell (Store apps, advertised
/// shortcuts). The shell resolves the target the shortcut points at.
fn shell_open_shortcut(path: &Path) -> Result<(), String> {
    let verb = to_wide(std::ffi::OsStr::new("open"));
    let file = to_wide(path.as_os_str());
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_FLAG_NO_UI,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    // SAFETY: `info` is a valid SHELLEXECUTEINFOW for the call; the strings
    // it points at outlive it.
    unsafe { ShellExecuteExW(&mut info) }.map_err(|e| format!("open_failed: {e}"))
}

/// The default value of an App Paths key, if it names an existing file.
fn app_path(exe: &str) -> Option<PathBuf> {
    let base = format!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\{exe}");
    let wow = format!(r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\App Paths\{exe}");
    for (root, key) in [
        (HKEY_LOCAL_MACHINE, base.as_str()),
        (HKEY_LOCAL_MACHINE, wow.as_str()),
        (HKEY_CURRENT_USER, base.as_str()),
    ] {
        if let Some(value) = reg_default_string(root, key) {
            let cleaned = value.trim().trim_matches('"').trim();
            let path = PathBuf::from(cleaned);
            if path.is_file() {
                return Some(prefer_execution_alias(path));
            }
        }
    }
    None
}

/// Store (packaged) apps register an App Paths entry pointing straight into
/// `Program Files\WindowsApps`, which a normal process may not be allowed to
/// start; the app execution alias in `%LOCALAPPDATA%\Microsoft\WindowsApps`
/// is the supported way to start the same program.
fn prefer_execution_alias(path: PathBuf) -> PathBuf {
    if !path.to_string_lossy().to_ascii_lowercase().contains(r"\windowsapps\") {
        return path;
    }
    let Some(file) = path.file_name() else {
        return path;
    };
    let Some(local) = std::env::var_os("LOCALAPPDATA") else {
        return path;
    };
    let alias = PathBuf::from(local).join(r"Microsoft\WindowsApps").join(file);
    if alias.is_file() { alias } else { path }
}

fn reg_default_string(root: HKEY, key: &str) -> Option<String> {
    let wide: Vec<u16> = key.encode_utf16().chain(std::iter::once(0)).collect();
    let mut buf = [0u16; 2048];
    let mut len = (buf.len() * 2) as u32;
    // SAFETY: a NUL-terminated key name, a null value name for the key's
    // default value, and a buffer sized by `len` bytes.
    unsafe {
        RegGetValueW(
            root,
            PCWSTR(wide.as_ptr()),
            PCWSTR::null(),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut len),
        )
    }
    .ok()
    .ok()?;
    Some(from_wide(&buf[..(len as usize / 2).min(buf.len())]))
}

/// A shortcut's target executable, its raw command line and its working
/// directory, read with the shell link COM object (no launch).
fn lnk_target(path: &Path) -> Option<(PathBuf, String, Option<PathBuf>)> {
    // SAFETY: COM is initialized once per process in `win::init`.
    let link: IShellLinkW = unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER) }.ok()?;
    let file: IPersistFile = link.cast().ok()?;
    let wide = to_wide(path.as_os_str());
    // SAFETY: the link object is loaded from an existing shortcut file.
    unsafe { file.Load(PCWSTR(wide.as_ptr()), STGM_READ) }.ok()?;
    let mut target = [0u16; 1024];
    // SAFETY: a valid out buffer; a null WIN32_FIND_DATAW asks for the path only.
    unsafe { link.GetPath(&mut target, std::ptr::null_mut(), 0) }.ok()?;
    let target = from_wide(&target);
    if target.trim().is_empty() {
        return None;
    }
    let mut args_buf = [0u16; 2048];
    // SAFETY: a valid out buffer; errors (no arguments) leave it empty.
    let args = if unsafe { link.GetArguments(&mut args_buf) }.is_ok() {
        from_wide(&args_buf)
    } else {
        String::new()
    };
    let mut dir_buf = [0u16; 1024];
    // SAFETY: as above.
    let cwd = if unsafe { link.GetWorkingDirectory(&mut dir_buf) }.is_ok() {
        let dir = from_wide(&dir_buf);
        (!dir.trim().is_empty()).then(|| PathBuf::from(dir))
    } else {
        None
    };
    Some((PathBuf::from(target), args, cwd))
}

/// Every `.lnk` under the user's and the common Start Menu Programs folders
/// as (file stem, path), bounded.
fn start_menu_shortcuts() -> Vec<(String, PathBuf)> {
    let mut dirs = Vec::new();
    if let Some(appdata) = std::env::var_os("APPDATA") {
        dirs.push(PathBuf::from(appdata).join(r"Microsoft\Windows\Start Menu\Programs"));
    }
    if let Some(program_data) = std::env::var_os("ProgramData") {
        dirs.push(PathBuf::from(program_data).join(r"Microsoft\Windows\Start Menu\Programs"));
    }
    let mut out = Vec::new();
    for dir in dirs {
        walk_shortcuts(&dir, 0, &mut out);
    }
    out
}

fn walk_shortcuts(dir: &Path, depth: usize, out: &mut Vec<(String, PathBuf)>) {
    if depth > 5 || out.len() >= MAX_SHORTCUTS {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= MAX_SHORTCUTS {
            return;
        }
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            walk_shortcuts(&path, depth + 1, out);
        } else if ext_lower(&path).as_deref() == Some("lnk")
            && let Some(stem) = path.file_stem()
        {
            out.push((stem.to_string_lossy().to_string(), path));
        }
    }
}

/// Wait until a visible window of one of `stems` is on screen, or the wait
/// runs out. `open` still answers ok when none shows (some apps start without
/// a window of their own, or are slow on first start).
fn wait_for_window(stems: &[String], wait: Duration) {
    let deadline = Instant::now() + wait;
    loop {
        if stems.iter().any(|stem| super::find_target(stem).is_ok()) {
            return;
        }
        if Instant::now() >= deadline {
            return;
        }
        std::thread::sleep(SHOW_POLL);
    }
}

/// How long `open` keeps looking for the new window to bring it to the front.
const FRONT_WAIT: Duration = Duration::from_millis(3000);

/// Bring the started app's window to the front. A process started from a
/// background client does not foreground itself, so the window may open
/// behind everything else and read as "nothing opened". `stems` are the
/// executable names the window may belong to (a Store app's own process,
/// found through its frame's hosted window); `names` are the everyday names
/// the user used and the display name, matched against a Store frame's title
/// only when no executable matches. Returns whether a window was found and
/// activated; `false` means no visible window exists for the app.
fn bring_to_front(stems: &[String], names: &[&str]) -> bool {
    let deadline = Instant::now() + FRONT_WAIT;
    loop {
        // The process's own window first: a title match could pick an older
        // window that merely mentions the name.
        if let Some((hwnd, iconic)) = find_front_window(stems, &[]) {
            activate(hwnd, iconic);
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(SHOW_POLL);
        if let Some((hwnd, iconic)) = find_front_window(stems, names) {
            activate(hwnd, iconic);
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(SHOW_POLL);
    }
}

/// The top-level window to foreground: the first visible, uncloaked window
/// whose owning process image matches one of `stems` (a Store app's frame
/// counts through its hosted window's process), else — with `names` — a
/// Store frame whose title says the name ("记事本", "无标题 - 记事本").
fn find_front_window(stems: &[String], names: &[&str]) -> Option<(isize, bool)> {
    let raws = super::probe::raw_windows();
    for w in &raws {
        if !w.visible || w.cloaked {
            continue;
        }
        if w.class == winlist::FRAME_HOST_CLASS {
            if w
                .hosted
                .iter()
                .any(|(_, pid, _)| super::probe::image_path(*pid).is_some_and(|p| stems.iter().any(|s| winlist::exe_matches(&p, s))))
            {
                return Some((w.hwnd, w.iconic));
            }
        } else if super::probe::image_path(w.pid).is_some_and(|p| stems.iter().any(|s| winlist::exe_matches(&p, s))) {
            return Some((w.hwnd, w.iconic));
        }
    }
    if names.is_empty() {
        return None;
    }
    raws.iter().find_map(|w| {
        if !w.visible || w.cloaked || w.class != winlist::FRAME_HOST_CLASS {
            return None;
        }
        let title = super::probe::title(w.hwnd).to_lowercase();
        names
            .iter()
            .any(|n| !n.trim().is_empty() && title.contains(&n.trim().to_lowercase()))
            .then_some((w.hwnd, w.iconic))
    })
}

/// Show and foreground `hwnd`. A process that is not the foreground process
/// may not take the foreground for itself: try directly first, then attach
/// this thread to the foreground thread's input queue, which makes the same
/// calls honor BringWindowToTop and SetForegroundWindow.
fn activate(hwnd: isize, iconic: bool) {
    let h = super::probe::hwnd(hwnd);
    // SAFETY: a top-level window handle from the window list; these calls
    // only show, raise and foreground that window.
    unsafe {
        let _ = ShowWindowAsync(h, if iconic { SW_RESTORE } else { SW_SHOW });
        let _ = BringWindowToTop(h);
        if SetForegroundWindow(h).as_bool() {
            return;
        }
        let cur_tid = GetCurrentThreadId();
        let fg = GetForegroundWindow();
        let fg_tid = GetWindowThreadProcessId(fg, None);
        if fg_tid == 0 || fg_tid == cur_tid {
            return;
        }
        if AttachThreadInput(cur_tid, fg_tid, true).as_bool() {
            let _ = BringWindowToTop(h);
            let _ = SetForegroundWindow(h);
            let _ = AttachThreadInput(cur_tid, fg_tid, false);
        }
    }
}

fn to_wide(s: &std::ffi::OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

fn from_wide(buf: &[u16]) -> String {
    let len = buf.iter().position(|u| *u == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_app_paths_resolve_existing_programs_and_refuse_missing_ones() {
        // Present on every Windows install.
        let notepad = app_path("notepad.exe").expect("notepad in App Paths or System32");
        assert!(notepad.is_file());
        assert!(app_path("definitely-no-such-app-xyz.exe").is_none());
    }

    #[test]
    fn launcher_refuses_blocked_apps_by_name_alias_and_path_without_starting() {
        let blocked: Vec<String> = ["taskmgr", "cmd", "SystemSettings", "explorer"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let mut launcher = WinLauncher::new(blocked, launch::windows_dir(std::env::var_os("SystemRoot")));
        for name in [
            "taskmgr",
            "Task Manager",
            "任务管理器",
            r"C:\Windows\System32\taskmgr.exe",
            "cmd",
            "Command Prompt",
            "设置",
            "explorer",
        ] {
            let err = launcher.open(name).unwrap_err();
            assert!(err.starts_with("blocked_app: "), "{name}: {err}");
        }
    }

    #[test]
    fn resolution_finds_installed_apps_without_starting_them() {
        let launcher = WinLauncher::new(Vec::new(), launch::windows_dir(std::env::var_os("SystemRoot")));
        for (name, expect) in [
            ("notepad", "notepad"),
            ("记事本", "notepad"),
            ("Calculator", "calculatorapp"),
            ("mspaint", "mspaint"),
        ] {
            let got = launcher.resolve(name).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(
                got.stems.iter().any(|s| s == expect),
                "{name}: resolved to {:?} ({:?})",
                got.stems,
                got.display
            );
        }
        let missing = launcher.resolve("definitely-no-such-app-xyz").unwrap_err();
        assert_eq!(missing, "open_not_found");
    }
}
