//! Ctrl+Alt+Del from a viewer (the Glass service only).
//!
//! Windows ignores an injected Ctrl+Alt+Del: only the real keys, or a
//! service asking with `SendSAS` (sas.dll), open the secure screen (lock,
//! switch user, Task Manager), and the latter only where the policy
//! "Disable or enable software Secure Attention Sequence" lets services
//! (`SoftwareSASGeneration` 1 or 3). The broker watches the viewer's keys and
//! asks when Delete goes down with Ctrl and Alt held.

use glass_core::keymap::{HID_LALT, HID_LCTRL, HID_RALT, HID_RCTRL};
use std::sync::Mutex;
use windows::core::{s, w};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD};

/// HID usages: Delete, and keypad Delete (with Num Lock off).
const HID_DELETE: u8 = 0x4C;
const HID_KP_DELETE: u8 = 0x63;

/// What to tell the person at the PC.
pub const NEEDS_POLICY: &str = "Ctrl+Alt+Del from the viewer needs a Windows setting on this PC (as administrator): Local Group Policy Editor (gpedit.msc) > Computer Configuration > Administrative Templates > Windows Components > Windows Logon Options > Disable or enable software Secure Attention Sequence > Enabled, with Services; or in the registry, HKLM\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Policies\\System, DWORD SoftwareSASGeneration = 1.";

/// Follows the viewer's Ctrl and Alt.
#[derive(Default)]
pub struct SasWatch {
    ctrl: u8,
    alt: u8,
}

impl SasWatch {
    /// True when this key completes Ctrl+Alt+Del.
    pub fn key(&mut self, hid: u8, down: bool) -> bool {
        let set = |m: &mut u8, bit: u8| {
            if down {
                *m |= bit
            } else {
                *m &= !bit
            }
        };
        match hid {
            HID_LCTRL => set(&mut self.ctrl, 1),
            HID_RCTRL => set(&mut self.ctrl, 2),
            HID_LALT => set(&mut self.alt, 1),
            HID_RALT => set(&mut self.alt, 2),
            HID_DELETE | HID_KP_DELETE => return down && self.ctrl != 0 && self.alt != 0,
            _ => {}
        }
        false
    }
}

/// The policy, if set.
fn policy() -> Option<u32> {
    let mut v = 0u32;
    let mut n = 4u32;
    unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!("SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Policies\\System"),
            w!("SoftwareSASGeneration"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut v as *mut u32 as *mut _),
            Some(&mut n),
        )
        .ok()
        .ok()?;
    }
    Some(v)
}

/// For the service's log, said once per session by the broker.
static NOTE: Mutex<Option<String>> = Mutex::new(None);

pub fn take_note() -> Option<String> {
    NOTE.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// Asks Windows for the secure screen (on the input thread; quick).
pub fn send() {
    let note = if !matches!(policy(), Some(1 | 3)) {
        NEEDS_POLICY.to_string()
    } else {
        match unsafe { LoadLibraryW(w!("sas.dll")) } {
            Ok(lib) => match unsafe { GetProcAddress(lib, s!("SendSAS")) } {
                Some(f) => {
                    let f: unsafe extern "system" fn(i32) = unsafe { std::mem::transmute(f) };
                    unsafe { f(0) }; // FALSE: from a service
                    "Ctrl+Alt+Del from the viewer: asked Windows for the secure screen.".into()
                }
                None => "Ctrl+Alt+Del from the viewer: sas.dll has no SendSAS.".into(),
            },
            Err(e) => format!("Ctrl+Alt+Del from the viewer: couldn't load sas.dll ({e})."),
        }
    };
    *NOTE.lock().unwrap_or_else(|e| e.into_inner()) = Some(note);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sas_needs_ctrl_and_alt_held() {
        let mut w = SasWatch::default();
        assert!(!w.key(HID_DELETE, true));
        assert!(!w.key(HID_LCTRL, true));
        assert!(!w.key(HID_DELETE, true));
        assert!(!w.key(HID_RALT, true));
        assert!(w.key(HID_DELETE, true));
        assert!(!w.key(HID_DELETE, false));
        assert!(w.key(HID_KP_DELETE, true));
        w.key(HID_LCTRL, false);
        assert!(!w.key(HID_DELETE, true));
    }
}
