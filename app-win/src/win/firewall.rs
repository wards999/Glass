//! Whether Windows Firewall lets Glass.exe in on public networks (M6b).
//!
//! Windows asks the first time Glass listens, and "Public networks" may
//! have been ticked there: then anyone on a café or hotel network can
//! reach the pairing prompt. The Glass service's own rule is private-only
//! (set when it's installed). Glass doesn't change firewall rules for the
//! app; it reads them and says where to change it.
//!
//! Read with `netsh advfirewall firewall show rule name=all dir=in
//! verbose`. Its field names are in Windows' language, so on a
//! non-English Windows nothing is found and nothing is said.

use std::os::windows::process::CommandExt;
use std::sync::atomic::{AtomicU8, Ordering};

/// 0 not checked yet, 1 not open on public networks, 2 open on them.
static STATE: AtomicU8 = AtomicU8::new(0);
static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Starts the check once (it takes a second or two).
pub fn check_in_background() {
    if STARTED.swap(true, Ordering::Relaxed) {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("glass-firewall-check".into())
        .spawn(|| {
            let open = open_on_public().unwrap_or(false);
            STATE.store(if open { 2 } else { 1 }, Ordering::Relaxed);
        });
}

/// Whether an enabled rule lets this program in on public networks (`None`
/// until checked).
pub fn public_open() -> Option<bool> {
    match STATE.load(Ordering::Relaxed) {
        0 => None,
        s => Some(s == 2),
    }
}

fn open_on_public() -> Option<bool> {
    let exe = std::env::current_exe().ok()?;
    let exe = exe.to_string_lossy().to_lowercase();
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let out = std::process::Command::new("netsh")
        .args([
            "advfirewall",
            "firewall",
            "show",
            "rule",
            "name=all",
            "dir=in",
            "verbose",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    Some(rules_open_public(
        &String::from_utf8_lossy(&out.stdout),
        &exe,
    ))
}

/// From `netsh`'s rule list: any enabled Allow rule for `exe` (lower case)
/// that includes the Public profile.
fn rules_open_public(text: &str, exe: &str) -> bool {
    let mut any = false;
    for block in text.split("\r\n\r\n").flat_map(|b| b.split("\n\n")) {
        let field = |name: &str| {
            block.lines().find_map(|l| {
                let (k, v) = l.split_once(':')?;
                (k.trim() == name).then(|| v.trim().to_lowercase())
            })
        };
        let program = block.lines().find_map(|l| {
            let l = l.trim();
            l.strip_prefix("Program:").map(|v| v.trim().to_lowercase())
        });
        if program.as_deref() != Some(exe) {
            continue;
        }
        let enabled = field("Enabled").is_some_and(|v| v == "yes");
        let allow = field("Action").is_some_and(|v| v == "allow");
        let public = field("Profiles").is_some_and(|v| v.contains("public") || v == "any");
        any |= enabled && allow && public;
    }
    any
}

#[cfg(test)]
mod tests {
    #[test]
    fn reads_netsh_rules() {
        let text = "Rule Name:                            Glass\r\n----------------------------------------------------------------------\r\nEnabled:                              Yes\r\nDirection:                            In\r\nProfiles:                             Domain,Private,Public\r\nGrouping:                             \r\nLocalIP:                              Any\r\nRemoteIP:                             Any\r\nProtocol:                             TCP\r\nProgram:                              C:\\Glass\\Glass.exe\r\nAction:                               Allow\r\n\r\nRule Name:                            Glass\r\nEnabled:                              Yes\r\nProfiles:                             Private\r\nProgram:                              C:\\Other\\Glass.exe\r\nAction:                               Allow\r\n";
        assert!(super::rules_open_public(text, "c:\\glass\\glass.exe"));
        assert!(!super::rules_open_public(text, "c:\\other\\glass.exe"));
        let off = text.replace("Enabled:                              Yes", "Enabled: No");
        assert!(!super::rules_open_public(&off, "c:\\glass\\glass.exe"));
    }
}
