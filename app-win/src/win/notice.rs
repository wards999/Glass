//! "Being viewed" notice on this PC's own screens (ADR 0041): a safety net
//! for whoever is sitting at the PC, always on while a viewer is connected,
//! never seen by the viewer (`WDA_EXCLUDEFROMCAPTURE`).
//!
//! - With the virtual display (the viewer sees a screen of its own), every
//!   other screen (the PC's own monitor, kept on beside it) is covered by a
//!   curtain: who is viewing, and a Disconnect button.
//! - Without it (the viewer sees this screen), a banner across the top of
//!   each screen that clicks through (the viewer's clicks land under it).
//!
//! Its own thread and windows; nothing on the frame path. Windows doesn't
//! let any window over the lock screen or a UAC prompt.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontIndirectW, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint, FillRect,
    InvalidateRect, RoundRect, SelectObject, SetBkMode, SetTextColor, CLEARTYPE_QUALITY, DT_CENTER,
    DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK, HDC, LOGFONTW, PAINTSTRUCT, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    GetDpiForMonitor, SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    MDT_EFFECTIVE_DPI,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect,
    GetWindowLongPtrW, LoadCursorW, MsgWaitForMultipleObjects, PeekMessageW, RegisterClassW,
    SetCursor, SetLayeredWindowAttributes, SetWindowDisplayAffinity, SetWindowLongPtrW,
    SetWindowPos, ShowWindow, TranslateMessage, GWLP_USERDATA, HTCLIENT, HWND_TOPMOST, IDC_ARROW,
    IDC_HAND, LWA_ALPHA, MSG, PM_REMOVE, QS_ALLINPUT, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SW_SHOWNOACTIVATE, WDA_EXCLUDEFROMCAPTURE, WM_LBUTTONUP, WM_MOUSEMOVE, WM_PAINT, WM_SETCURSOR,
    WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
    WS_POPUP,
};

/// Set by the notice's Disconnect in the in-app host; `run_session` ends
/// the session on it (the service's helper asks the service instead).
pub static END: AtomicBool = AtomicBool::new(false);
/// This process is the service's screen helper: Disconnect asks the
/// service to end the session (it says Bye to the viewer).
pub static IN_SERVICE: AtomicBool = AtomicBool::new(false);

struct View {
    /// Who is viewing, as the viewer named itself.
    who: String,
    /// The screen the viewer sees (GDI name), and whether it's the virtual
    /// display (the others get curtains) or this PC's own (banners).
    captured: String,
    virtual_display: bool,
}

static VIEW: Mutex<Option<View>> = Mutex::new(None);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the viewer sees now (the notice follows a view change).
pub fn set_view(captured: &str, virtual_display: bool) {
    if let Some(v) = lock(&VIEW).as_mut() {
        v.captured = captured.to_string();
        v.virtual_display = virtual_display;
    }
}

/// The notice for one session; gone when dropped.
pub struct Notice {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Notice {
    pub fn start(who: &str, captured: &str) -> Self {
        END.store(false, Ordering::Relaxed);
        *lock(&VIEW) = Some(View {
            who: if who.is_empty() {
                "Another computer".into()
            } else {
                format!("\u{201C}{who}\u{201D}")
            },
            captured: captured.to_string(),
            virtual_display: false,
        });
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        let thread = std::thread::Builder::new()
            .name("being-viewed notice".into())
            .spawn(move || run(&s))
            .ok();
        Self { stop, thread }
    }
}

impl Drop for Notice {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        *lock(&VIEW) = None;
    }
}

const CURTAIN: isize = 1;
const BANNER: isize = 2;

/// (kind, rect, dpi) for each window wanted now.
fn wanted() -> (String, Vec<(isize, RECT, u32)>) {
    let Some((who, captured, vd)) = lock(&VIEW)
        .as_ref()
        .map(|v| (v.who.clone(), v.captured.clone(), v.virtual_display))
    else {
        return (String::new(), Vec::new());
    };
    let mut out = Vec::new();
    for m in super::capture::monitors().unwrap_or_default() {
        let mut dpi = (96u32, 96u32);
        unsafe {
            let _ = GetDpiForMonitor(m.hmon, MDT_EFFECTIVE_DPI, &mut dpi.0, &mut dpi.1);
        }
        let r = RECT {
            left: m.left,
            top: m.top,
            right: m.left + m.width as i32,
            bottom: m.top + m.height as i32,
        };
        if vd {
            if m.name != captured {
                out.push((CURTAIN, r, dpi.0));
            }
        } else {
            let s = |v: i32| v * dpi.0 as i32 / 96;
            let bw = s(640).min(m.width as i32);
            let left = m.left + (m.width as i32 - bw) / 2;
            out.push((
                BANNER,
                RECT {
                    left,
                    top: m.top + s(8),
                    right: left + bw,
                    bottom: m.top + s(8) + s(40),
                },
                dpi.0,
            ));
        }
    }
    (who, out)
}

static TEXT: Mutex<String> = Mutex::new(String::new());

fn run(stop: &AtomicBool) {
    unsafe {
        let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let Ok(inst) = GetModuleHandleW(None) else {
            return;
        };
        let class = w!("GlassBeingViewed");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: inst.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc); // already registered from an earlier session: fine
        let mut shown: Vec<(isize, RECT, u32, HWND)> = Vec::new();
        let mut last_layout = Instant::now() - Duration::from_secs(10);
        while !stop.load(Ordering::Relaxed) {
            if last_layout.elapsed() >= Duration::from_millis(500) {
                last_layout = Instant::now();
                let (who, want) = wanted();
                let renamed = *lock(&TEXT) != who;
                *lock(&TEXT) = who;
                let same = want.len() == shown.len()
                    && want
                        .iter()
                        .zip(&shown)
                        .all(|(a, b)| a.0 == b.0 && a.1 == b.1 && a.2 == b.2);
                if !same {
                    for s in shown.drain(..) {
                        let _ = DestroyWindow(s.3);
                    }
                    for (kind, r, dpi) in want {
                        let ex = if kind == CURTAIN {
                            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE
                        } else {
                            WS_EX_TOPMOST
                                | WS_EX_TOOLWINDOW
                                | WS_EX_NOACTIVATE
                                | WS_EX_LAYERED
                                | WS_EX_TRANSPARENT
                        };
                        if let Ok(h) = CreateWindowExW(
                            ex,
                            class,
                            w!("Glass: this PC is being viewed"),
                            WS_POPUP,
                            r.left,
                            r.top,
                            r.right - r.left,
                            r.bottom - r.top,
                            None,
                            None,
                            Some(inst.into()),
                            None,
                        ) {
                            SetWindowLongPtrW(h, GWLP_USERDATA, kind);
                            if kind == BANNER {
                                let _ = SetLayeredWindowAttributes(h, COLORREF(0), 235, LWA_ALPHA);
                            }
                            let _ = SetWindowDisplayAffinity(h, WDA_EXCLUDEFROMCAPTURE);
                            let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
                            shown.push((kind, r, dpi, h));
                        }
                    }
                } else {
                    for s in &shown {
                        // Stay on top of whatever came up since.
                        let _ = SetWindowPos(
                            s.3,
                            Some(HWND_TOPMOST),
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                        );
                        // Redrawn only when it says something new: every
                        // redraw showed as a flicker (9 Dec).
                        if renamed {
                            let _ = InvalidateRect(Some(s.3), None, false);
                        }
                    }
                }
            }
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            MsgWaitForMultipleObjects(None, false, 100, QS_ALLINPUT);
        }
        for s in shown {
            let _ = DestroyWindow(s.3);
        }
    }
}

fn dpi_of(h: HWND) -> i32 {
    unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(h).max(96) as i32 }
}

/// The curtain's Disconnect button, in client coordinates.
fn button(h: HWND, client: &RECT) -> RECT {
    let s = |v: i32| v * dpi_of(h) / 96;
    let cx = (client.left + client.right) / 2;
    let cy = (client.top + client.bottom) / 2;
    RECT {
        left: cx - s(110),
        top: cy + s(70),
        right: cx + s(110),
        bottom: cy + s(118),
    }
}

fn font(h: HWND, px: i32, bold: bool) -> windows::Win32::Graphics::Gdi::HFONT {
    let mut lf = LOGFONTW {
        lfHeight: -(px * dpi_of(h) / 96),
        lfWeight: if bold { 600 } else { 400 },
        lfQuality: CLEARTYPE_QUALITY,
        ..Default::default()
    };
    for (i, c) in "Segoe UI".encode_utf16().enumerate() {
        lf.lfFaceName[i] = c;
    }
    unsafe { CreateFontIndirectW(&lf) }
}

#[allow(clippy::too_many_arguments)] // a drawing helper
unsafe fn text(
    hdc: HDC,
    h: HWND,
    s: &str,
    mut r: RECT,
    px: i32,
    bold: bool,
    colour: u32,
    flags: u32,
) {
    let f = font(h, px, bold);
    let old = SelectObject(hdc, f.into());
    SetTextColor(hdc, COLORREF(colour));
    let mut w: Vec<u16> = s.encode_utf16().collect();
    DrawTextW(
        hdc,
        &mut w,
        &mut r,
        windows::Win32::Graphics::Gdi::DRAW_TEXT_FORMAT(flags) | DT_NOPREFIX,
    );
    SelectObject(hdc, old);
    let _ = DeleteObject(f.into());
}

unsafe extern "system" fn proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let kind = GetWindowLongPtrW(h, GWLP_USERDATA);
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let screen = BeginPaint(h, &mut ps);
            let mut c = RECT::default();
            let _ = GetClientRect(h, &mut c);
            // Drawn off screen, then shown in one go (no flicker).
            let hdc = windows::Win32::Graphics::Gdi::CreateCompatibleDC(Some(screen));
            let bmp =
                windows::Win32::Graphics::Gdi::CreateCompatibleBitmap(screen, c.right, c.bottom);
            let old_bmp = SelectObject(hdc, bmp.into());
            let who = lock(&TEXT).clone();
            let s = |v: i32| v * dpi_of(h) / 96;
            // COLORREF is 0x00BBGGRR.
            let bg = CreateSolidBrush(COLORREF(if kind == CURTAIN {
                0x00201a16
            } else {
                0x00163cb0
            }));
            FillRect(hdc, &c, bg);
            let _ = DeleteObject(bg.into());
            SetBkMode(hdc, TRANSPARENT);
            if kind == CURTAIN {
                let cy = (c.top + c.bottom) / 2;
                text(
                    hdc,
                    h,
                    &format!("{who} is viewing and controlling this PC"),
                    RECT {
                        left: c.left + s(40),
                        top: cy - s(90),
                        right: c.right - s(40),
                        bottom: cy - s(30),
                    },
                    30,
                    true,
                    0x00ffffff,
                    (DT_CENTER | DT_WORDBREAK).0,
                );
                text(
                    hdc,
                    h,
                    "With Glass. They see a screen of their own, not this one. If you didn't expect this, end it here.",
                    RECT { left: c.left + s(80), top: cy - s(20), right: c.right - s(80), bottom: cy + s(50) },
                    16,
                    false,
                    0x00d8d0c8,
                    (DT_CENTER | DT_WORDBREAK).0,
                );
                let b = button(h, &c);
                let brush = CreateSolidBrush(COLORREF(0x002f2fd0));
                let old = SelectObject(hdc, brush.into());
                let _ = RoundRect(hdc, b.left, b.top, b.right, b.bottom, s(12), s(12));
                SelectObject(hdc, old);
                let _ = DeleteObject(brush.into());
                text(
                    hdc,
                    h,
                    "Disconnect",
                    b,
                    17,
                    true,
                    0x00ffffff,
                    (DT_CENTER | DT_VCENTER | DT_SINGLELINE).0,
                );
            } else {
                text(
                    hdc,
                    h,
                    &format!("{who} is viewing and controlling this PC (Glass)"),
                    c,
                    15,
                    true,
                    0x00ffffff,
                    (DT_CENTER | DT_VCENTER | DT_SINGLELINE).0,
                );
            }
            let _ = windows::Win32::Graphics::Gdi::BitBlt(
                screen,
                0,
                0,
                c.right,
                c.bottom,
                Some(hdc),
                0,
                0,
                windows::Win32::Graphics::Gdi::SRCCOPY,
            );
            SelectObject(hdc, old_bmp);
            let _ = DeleteObject(bmp.into());
            let _ = windows::Win32::Graphics::Gdi::DeleteDC(hdc);
            let _ = EndPaint(h, &ps);
            LRESULT(0)
        }
        windows::Win32::UI::WindowsAndMessaging::WM_ERASEBKGND => LRESULT(1),
        WM_SETCURSOR if kind == CURTAIN && (lp.0 & 0xffff) as u32 == HTCLIENT => {
            let mut c = RECT::default();
            let _ = GetClientRect(h, &mut c);
            let mut p = windows::Win32::Foundation::POINT::default();
            let _ = windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut p);
            let _ = windows::Win32::Graphics::Gdi::ScreenToClient(h, &mut p);
            let b = button(h, &c);
            let over = p.x >= b.left && p.x < b.right && p.y >= b.top && p.y < b.bottom;
            SetCursor(LoadCursorW(None, if over { IDC_HAND } else { IDC_ARROW }).ok());
            LRESULT(1)
        }
        WM_MOUSEMOVE => LRESULT(0),
        WM_LBUTTONUP if kind == CURTAIN => {
            let (x, y) = (
                (lp.0 & 0xffff) as i16 as i32,
                ((lp.0 >> 16) & 0xffff) as i16 as i32,
            );
            let mut c = RECT::default();
            let _ = GetClientRect(h, &mut c);
            let b = button(h, &c);
            if x >= b.left && x < b.right && y >= b.top && y < b.bottom {
                if IN_SERVICE.load(Ordering::Relaxed) {
                    let _ = super::service::request_end();
                } else {
                    END.store(true, Ordering::Relaxed);
                }
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(h, msg, wp, lp),
    }
}
