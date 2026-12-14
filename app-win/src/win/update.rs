//! Updates on request (ADR 0044), the PC side: Windows' own curl.exe and
//! tar.exe fetch and unpack; core picks the release and checks the file.
//! Nothing runs on its own: only the Settings and tray buttons call these.

use std::path::{Path, PathBuf};
use std::process::Command;

/// A newer build on GitHub, or nothing newer.
pub enum Check {
    Newer(glass_core::update::Pick),
    Newest,
}

/// Where downloads go: `%LOCALAPPDATA%\Glass\updates`.
fn updates_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Glass")
        .join("updates")
}

/// Removes earlier updates' unpacked builds (`updates\Glass-win-*`), all
/// but the one this Glass runs from (2026-12-14: each update left one
/// behind). After 30 s, on its own thread: an updated Glass starts while the
/// one it replaces is still quitting.
pub fn tidy() {
    let _ = std::thread::Builder::new()
        .name("update-tidy".into())
        .spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(30));
            let here = std::env::current_exe()
                .ok()
                .and_then(|e| e.parent().map(Path::to_path_buf));
            let Ok(entries) = std::fs::read_dir(updates_dir()) else {
                return;
            };
            for e in entries.flatten() {
                let p = e.path();
                let old = p.is_dir()
                    && e.file_name().to_string_lossy().starts_with("Glass-win-")
                    && here.as_deref().is_none_or(|h| !h.starts_with(&p));
                if old {
                    let _ = std::fs::remove_dir_all(&p);
                }
            }
        });
}

/// Windows' own tools (System32), not whatever is first on the PATH.
fn system_tool(name: &str) -> PathBuf {
    std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join("System32")
        .join(name)
}

fn hidden(cmd: &mut Command) -> &mut Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW)
}

/// Asks GitHub for the newest release (one request, about 100 KB).
pub fn check() -> Result<Check, String> {
    let out = hidden(
        Command::new(system_tool("curl.exe"))
            .args([
                "-fsSL",
                "--max-time",
                "20",
                "-H",
                "Accept: application/vnd.github+json",
            ])
            .args(["-A", "Glass-updater"])
            .arg(glass_core::update::RELEASES_URL),
    )
    .output()
    .map_err(|e| format!("couldn't run curl: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "couldn't reach GitHub ({})",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let json = String::from_utf8_lossy(&out.stdout);
    Ok(
        match glass_core::update::pick(&json, glass_core::BUILD, false)? {
            Some(p) => Check::Newer(p),
            None => Check::Newest,
        },
    )
}

/// Downloads `p`, checks its SHA-256 and unpacks it; returns the new
/// build's folder (the one holding Glass.exe and glass-cli.exe).
pub fn fetch(p: &glass_core::update::Pick, progress: &dyn Fn(&str)) -> Result<PathBuf, String> {
    let dir = updates_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("couldn't make {}: {e}", dir.display()))?;
    let zip = dir.join(format!("Glass-win-{}.zip", p.tag));
    progress(&format!("Downloading {} \u{2026}", p.tag));
    let ok = hidden(
        Command::new(system_tool("curl.exe"))
            .args(["-fsSL", "--max-time", "600", "-A", "Glass-updater", "-o"])
            .arg(&zip)
            .arg(&p.url),
    )
    .status()
    .map_err(|e| format!("couldn't run curl: {e}"))?;
    if !ok.success() {
        let _ = std::fs::remove_file(&zip);
        return Err("the download failed".into());
    }
    progress("Checking the download \u{2026}");
    let got = glass_core::update::sha256_file(&zip).map_err(|e| e.to_string())?;
    if got != p.sha256 {
        let _ = std::fs::remove_file(&zip);
        return Err(format!(
            "the download doesn't match GitHub's fingerprint for it (got {}, expected {}): not installed",
            &got[..12],
            &p.sha256[..12]
        ));
    }
    progress("Unpacking \u{2026}");
    let folder = dir.join(format!("Glass-win-{}", p.tag));
    let _ = std::fs::remove_dir_all(&folder);
    let ok = hidden(
        Command::new(system_tool("tar.exe"))
            .arg("-xf")
            .arg(&zip)
            .arg("-C")
            .arg(&dir),
    )
    .status()
    .map_err(|e| format!("couldn't run tar: {e}"))?;
    let _ = std::fs::remove_file(&zip);
    if !ok.success()
        || !folder.join("Glass.exe").is_file()
        || !folder.join("glass-cli.exe").is_file()
    {
        return Err("the download didn't unpack as a Glass build".into());
    }
    Ok(folder)
}

/// Installs the build in `folder`: with the Glass service, the new
/// glass-cli installs it (Windows asks for administrator rights; it copies
/// the build to Program Files and restarts the service) and the new Glass
/// starts from there; without it, the new Glass starts from `folder`.
/// Returns the Glass.exe to start; the caller quits once it has.
pub fn install(folder: &Path, service: bool) -> Result<PathBuf, String> {
    if !service {
        return Ok(folder.join("Glass.exe"));
    }
    let cli = folder.join("glass-cli.exe");
    let code = run_elevated_wait(&cli, "service install")?;
    if code != 0 {
        return Err(format!(
            "installing the service failed (exit {code}; see C:\\ProgramData\\Glass\\service.log)"
        ));
    }
    Ok(super::service::install_dir().join("Glass.exe"))
}

/// Starts `exe` as the new Glass; `--restarted`: it waits for this one to
/// quit instead of handing over to it.
pub fn start(exe: &Path) -> Result<(), String> {
    Command::new(exe)
        .arg("--restarted")
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("couldn't start the new Glass: {e}"))
}

/// Runs `exe args` as administrator (Windows asks) and waits for it.
fn run_elevated_wait(exe: &Path, args: &str) -> Result<u32, String> {
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE};
    use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
    let wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
    let file = wide(&exe.to_string_lossy());
    let params = wide(args);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    unsafe {
        ShellExecuteExW(&mut info).map_err(|_| "administrator rights weren't given".to_string())?;
        if info.hProcess.is_invalid() {
            return Err("the installer didn't start".into());
        }
        WaitForSingleObject(info.hProcess, INFINITE);
        let mut code = 1u32;
        let _ = GetExitCodeProcess(info.hProcess, &mut code);
        let _ = CloseHandle(info.hProcess);
        Ok(code)
    }
}
