//! `glass connect`: the Windows viewer (M3b). Shows a paired host (a Mac or
//! another PC) full screen and sends this PC's mouse and keyboard to it.
//!
//! - Render thread: frames from core -> D3D11VA decode -> video processor ->
//!   flip-model swap chain (one frame of latency). Only the newest decoded
//!   picture is shown; older ones are "superseded".
//! - UI thread: the window, a low-level keyboard hook (so Win, Alt+Tab and
//!   friends go to the host while the window is in front), mouse messages,
//!   and the host's pointer shape as this PC's own cursor (no round trip).
//! - A control bar drops down from a floating handle (`bar.rs`): view, colour,
//!   full screen, pin, disconnect, status.
//! - Local chords, never sent: Ctrl+Alt+Shift+F full screen/window,
//!   Ctrl+Alt+Shift+R next view mode (M3c), Ctrl+Alt+Shift+Q disconnect,
//!   Ctrl+Alt+Shift+M game mouse on/off.
//! - Game mouse (v22): while a game on the host holds its pointer (hidden
//!   and confined, `CursorInfo::captured`), this PC's mouse movement goes as
//!   relative movement from raw input, and the local pointer is kept inside
//!   the window, so the game's view turns as it would with a mouse there.
//! - 4:2:0 decodes on D3D11VA (any GPU); 4:4:4 on NVDEC (`decode444.rs`),
//!   falling back to asking the host for 4:2:0 if that fails.
//!
//! LATER(M5): on-screen stats overlay; display-linked pacing.

use super::bar::{self, Bar, Handle};
use super::decode::{Decoder, Picture};
use super::decode444::{self, CudaDecoder, Planar};
use super::present::{fit, Presenter};
use super::stats_box::StatsBox;
use super::{d3d, Res};
use glass_core::clock;
use glass_core::input::{BUTTON_BACK, BUTTON_FORWARD, BUTTON_LEFT, BUTTON_MIDDLE, BUTTON_RIGHT};
use glass_core::keymap::{pc_key_for_mac, win_scan_to_hid, PcModifierRule};
use glass_core::net::{Client, ViewerHello, Wait};
use glass_core::protocol::{
    CAP_HEVC_444, CAP_PREFER_420, HOST_CAP_444, HOST_CAP_VIEW_MODES, HOST_OS_MAC, HOST_OS_WINDOWS,
    MODE_COUNT, MODE_FIT, MODE_FIT_LARGER, MODE_FIT_MORE_SPACE, NOTICE_NONE,
};
use glass_core::recording::CHROMA_444;
use glass_core::scorecard::Scorecard;
use glass_core::stats::{StatRing, Summary};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D11::{ID3D11Texture2D, D3D11_TEXTURE2D_DESC};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, CreateBitmap, CreateDIBSection, DeleteObject, EnumDisplaySettingsW,
    GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, ScreenToClient, BITMAPINFO,
    BITMAPV5HEADER, BI_BITFIELDS, DEVMODEW, DIB_RGB_COLORS, ENUM_CURRENT_SETTINGS, HGDIOBJ,
    MONITORINFO, MONITORINFOEXW, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, VIRTUAL_KEY, VK_C, VK_CONTROL, VK_F, VK_M, VK_MENU,
    VK_Q, VK_R, VK_S, VK_SHIFT, VK_W,
};
use windows::Win32::UI::Input::{
    GetRawInputData, RegisterRawInputDevices, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUT,
    RAWINPUTDEVICE, RAWINPUTDEVICE_FLAGS, RAWINPUTHEADER, RIDEV_REMOVE, RID_INPUT, RIM_TYPEMOUSE,
};
use windows::Win32::UI::WindowsAndMessaging::*;

/// How the viewer runs.
#[derive(Clone)]
pub struct Options {
    pub windowed: bool,
    pub seconds: Option<f64>,
    /// Key rule; `None` = from the host: Ctrl acts as ⌘ on a Mac host, keys
    /// stay as labelled on a PC host.
    pub rule: Option<PcModifierRule>,
    /// Ask for 4:4:4 when possible (else 4:2:0, which uses less bandwidth).
    pub full_colour: bool,
    /// Share the clipboard with the host (M5c).
    pub clipboard: bool,
    /// Send Windows' own shortcuts (Win, Alt+Tab, Ctrl+Esc) straight to
    /// the host with a keyboard hook, while Glass is in front. Off by
    /// default: Windows Defender took the hook for a keylogger (m5-test13);
    /// the bar's Keys menu sends them instead.
    pub hook_shortcuts: bool,
    /// Present for variable refresh (G-Sync/FreeSync) when the system can:
    /// each frame shown as it arrives, not at the next fixed refresh. Off by
    /// default: on a screen without it, full screen would tear.
    pub variable_refresh: bool,
    /// Send `Pace` (the timing lock, v20): off unless a scorecard trial
    /// turns it on (`--try pace=0,1`).
    pub pace: bool,
    /// A scorecard session (ADR 0033): the host streams its test scene, this
    /// viewer scores it and ends the session when the scene is over.
    pub scorecard: bool,
    /// The photo test (ADR 0042, `--photos`): its trials (name, `Tune`
    /// values); the session ends when it's done.
    pub photos: Option<glass_core::phototest::Plan>,
    /// With the sound off here, the host plays it on its own speakers
    /// (Settings; off: silent on both machines).
    pub sound_on_host: bool,
    /// Relative mouse movement while a game on the host holds its pointer
    /// (Settings, a trial; Ctrl+Alt+Shift+M switches it while viewing).
    pub game_mouse: bool,
    /// The steadier sound buffer, fixed (`--sound-steady`, for tests).
    pub sound_steady: bool,
    /// The sound buffer chooses by itself (the app always; the CLI unless
    /// `--sound-steady` / `--sound-lowest`); over `sound_steady`.
    pub sound_auto: bool,
    /// Wi-Fi pauses (Settings, a trial): 0 give up quickly, 1 wait them
    /// out (`--try nackwait=1`), 2 compare both (switching every 30 s).
    pub wifi_pauses: u8,
    /// A test session another machine started here (ADR 0038): its id, in
    /// the results ("test 7: started from another machine") for `glass test`.
    pub test_id: Option<u32>,
}

/// The display scaling of the monitor at `r` (percent; 0 if unknown).
fn monitor_scale_pct(r: &RECT) -> u16 {
    use windows::Win32::Graphics::Gdi::MonitorFromRect;
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    unsafe {
        let hmon = MonitorFromRect(r, MONITOR_DEFAULTTONEAREST);
        let (mut x, mut y) = (0u32, 0u32);
        if GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut x, &mut y).is_ok() && x > 0 {
            (x * 100 / 96) as u16
        } else {
            0
        }
    }
}

/// Made before connecting: the GPU, and what `Hello` tells the host.
pub struct Prepared {
    gpu: d3d::Gpu,
    pub hello: ViewerHello,
    /// Monitor the window opens on: (full rect, work area, "WxH @ Hz").
    monitor: (RECT, RECT, String),
}

/// The GPU, the screen under the pointer and whether 4:4:4 can be decoded
/// (NVDEC); `mode` is the view mode to ask for; `full_colour` asks for 4:4:4
/// from the start (else 4:2:0, switchable later).
pub fn prepare(mode: u8, full_colour: bool) -> Res<Prepared> {
    d3d::init_process();
    // FFmpeg's own warnings would clutter the console; errors are reported.
    unsafe { ffmpeg_sys_next::av_log_set_level(ffmpeg_sys_next::AV_LOG_ERROR) };
    let gpu = d3d::Gpu::new_for_viewer()?;
    let (mon, work, desc, hz) = monitor_at_pointer();
    let mut caps = if decode444::available(&gpu.device) {
        CAP_HEVC_444
    } else {
        0
    };
    if !full_colour {
        caps |= CAP_PREFER_420;
    }
    Ok(Prepared {
        hello: ViewerHello {
            display_w: (mon.right - mon.left) as u16,
            display_h: (mon.bottom - mon.top) as u16,
            refresh_hz: hz,
            scale_pct: monitor_scale_pct(&mon),
            caps,
            mode: mode.min(MODE_COUNT - 1),
        },
        gpu,
        monitor: (mon, work, desc),
    })
}

/// "Mac's screen", "fit to this PC", ...
pub fn mode_name(m: u8) -> &'static str {
    match m {
        MODE_FIT => "View 1 of 4: Fit (fills this screen, sharp text)",
        MODE_FIT_MORE_SPACE => "View 2 of 4: More space (smaller text)",
        MODE_FIT_LARGER => "View 3 of 4: Larger (bigger text)",
        _ => "View 4 of 4: Host's own screen (may show black bars)",
    }
}

const WM_RENDER_DONE: u32 = WM_APP + 1;
/// Posted by the keyboard hook: toggle full screen (outside the hook).
const WM_TOGGLE_FULLSCREEN: u32 = WM_APP + 2;
/// Posted by the render thread: the stream's size/mode changed.
const WM_STREAM_CHANGED: u32 = WM_APP + 3;
/// Posted by the keyboard hook: ask the host for the next view mode.
const WM_NEXT_MODE: u32 = WM_APP + 4;
/// Posted by the keyboard hook: full colour (4:4:4) on/off.
const WM_TOGGLE_444: u32 = WM_APP + 5;
const TIMER_CURSOR: usize = 1;
const TIMER_SHOT: usize = 2;
const TIMER_FRONT: usize = 4;

/// Brings the viewer to the front. Windows refuses SetForegroundWindow from
/// a thread that doesn't have the input (the viewer starts on a worker
/// thread of the Glass window), so borrow the front window's input briefly.
/// (m3f-test12: the viewer opened behind the Glass window.)
unsafe fn to_front(hwnd: HWND) {
    use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    let fg = GetForegroundWindow();
    if fg == hwnd {
        return;
    }
    let theirs = GetWindowThreadProcessId(fg, None);
    let mine = GetCurrentThreadId();
    let attached = theirs != 0 && theirs != mine && AttachThreadInput(mine, theirs, true).as_bool();
    let _ = BringWindowToTop(hwnd);
    let _ = SetForegroundWindow(hwnd);
    let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(Some(hwnd));
    if attached {
        let _ = AttachThreadInput(mine, theirs, false);
    }
}

thread_local! {
    static DEBUG_SHOT: RefCell<Option<std::path::PathBuf>> = const { RefCell::new(None) };
}

/// Saves the top 300 px of `hwnd`'s area on screen as a 24-bit BMP (debug).
pub(super) unsafe fn save_shot(hwnd: HWND, path: &std::path::Path) {
    use windows::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, GetDC, GetDIBits, ReleaseDC,
        SelectObject, BITMAPINFOHEADER, BI_RGB, SRCCOPY,
    };
    let mut r = RECT::default();
    let _ = GetWindowRect(hwnd, &mut r);
    let (w, h) = (r.right - r.left, (r.bottom - r.top).min(800));
    if w <= 0 || h <= 0 {
        return;
    }
    let screen = GetDC(None);
    let mem = CreateCompatibleDC(Some(screen));
    let bmp = CreateCompatibleBitmap(screen, w, h);
    let old = SelectObject(mem, bmp.into());
    let _ = BitBlt(mem, 0, 0, w, h, Some(screen), r.left, r.top, SRCCOPY);
    let mut info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: h,
            biPlanes: 1,
            biBitCount: 24,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let stride = ((w * 3 + 3) & !3) as usize;
    let mut px = vec![0u8; stride * h as usize];
    GetDIBits(
        mem,
        bmp,
        0,
        h as u32,
        Some(px.as_mut_ptr() as *mut _),
        &mut info,
        DIB_RGB_COLORS,
    );
    SelectObject(mem, old);
    let _ = DeleteObject(bmp.into());
    let _ = DeleteDC(mem);
    ReleaseDC(None, screen);
    let mut f = Vec::with_capacity(54 + px.len());
    f.extend_from_slice(b"BM");
    f.extend_from_slice(&((54 + px.len()) as u32).to_le_bytes());
    f.extend_from_slice(&[0; 4]);
    f.extend_from_slice(&54u32.to_le_bytes());
    let hdr = std::slice::from_raw_parts(&info.bmiHeader as *const _ as *const u8, 40);
    f.extend_from_slice(hdr);
    f.extend_from_slice(&px);
    let _ = std::fs::write(path, f);
}

/// Shared by the UI and render threads.
struct Shared {
    client: Client,
    /// This PC can decode 4:4:4, and it hasn't failed.
    can_444: AtomicBool,
    /// The user wants 4:4:4 (Ctrl+Alt+Shift+C, `--colour`).
    want_444: AtomicBool,
    /// The view mode last asked for.
    mode: AtomicU8,
    stop: AtomicBool,
    reason: Mutex<Option<String>>,
    /// Client size, `w << 32 | h` (UI -> render).
    size: AtomicU64,
    rule: PcModifierRule,
    /// The on-screen stats are on (UI), and their latest text (render).
    show_stats: AtomicBool,
    stats_text: Mutex<String>,
    stats_gen: AtomicU32,
    /// Key presses this viewer sent (for the report).
    keys_sent: AtomicU32,
    /// Scoring the host's test scene (ADR 0033).
    scorecard: bool,
    /// The photo test's trials (ADR 0042).
    photos: Option<glass_core::phototest::Plan>,
    /// This screen's refresh (Hz), and the Rate menu's cap (0: none).
    screen_hz: u32,
    frame_cap: AtomicU32,
    variable_refresh: bool,
    pace: bool,
    /// Capture → screen p50 (µs, 0 = not yet), for keeping the sound with
    /// the picture (render thread → UI thread).
    picture_us: AtomicU32,
    /// The host's sound playing here (M4b step 3): the output's own delay
    /// (ms), and why it isn't playing, for the results.
    sound_output_ms: AtomicU32,
    sound_problem: Mutex<Option<String>>,
    /// The output's low-latency period (µs; 0: the usual), trial `soundlow`.
    sound_period_us: AtomicU32,
    sound_low_note: Mutex<Option<String>>,
    /// The bar's Sound menu (v21): on here, the volume (%), and where the
    /// sound goes while off (`Options::sound_on_host`).
    sound_on: AtomicBool,
    volume: AtomicU32,
    sound_on_host: bool,
    /// What the player applies (an `f32`'s bits; 0 while off).
    gain: Arc<AtomicU32>,
    /// Sound against picture, once a second while both come (ms): the sum
    /// of sound minus picture, samples, lowest, highest, and the sum of the
    /// sound queued here.
    av: Mutex<[f64; 5]>,
    clipboard: bool,
    /// The keyboard hook is wanted (`Options::hook_shortcuts`).
    hook: bool,
    /// Game mouse wanted (`Options::game_mouse`; Ctrl+Alt+Shift+M).
    game_mouse: AtomicBool,
    /// This PC's Wi-Fi link during the session (M4 step 5).
    wifi: super::wlan::WifiWatch,
}

impl Shared {
    /// 4:4:4 if this PC can decode it and the user wants it.
    fn allow_444(&self) -> bool {
        self.can_444.load(Ordering::Relaxed) && self.want_444.load(Ordering::Relaxed)
    }

    fn end(&self, why: &str) {
        let mut r = self.reason.lock().unwrap_or_else(|e| e.into_inner());
        if r.is_none() {
            *r = Some(why.to_string());
        }
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[derive(Default, Clone, Copy)]
struct ModeCount {
    decoded: u64,
    shown: u64,
    bursts: u64,
    most_dropped: u64,
}

#[derive(Default)]
struct Report {
    frames: u64,
    bytes: u64,
    presented: u64,
    superseded: u64,
    /// By colour ([4:2:0, 4:4:4]): pictures decoded, shown, and shown after
    /// dropping two or more decoded ones at once (a burst that arrived
    /// together: a short animation can vanish that way), the most dropped
    /// at once (m5-test30: card animations missing in 4:4:4 only).
    by_mode: [ModeCount; 2],
    /// The scorecard, once it's done (ADR 0033).
    scorecard: Option<String>,
    decode_errors: u64,
    /// Decoders started again after taking frames without a picture.
    decoder_resets: u64,
    last_error: Option<String>,
    /// What was shown, in order ("fit to this PC 2560x1440 4:4:4 (NVDEC)").
    views: Vec<String>,
    exact_present: bool,
    /// Variable refresh: `None` not asked for, else whether it's in use.
    vrr: Option<bool>,
    /// Send timing locked to this screen (v20): `Pace` messages sent, the
    /// sum of their shifts (µs), and the refresh period measured (ns).
    pace_sent: u32,
    pace_total_us: i64,
    pace_period_ns: u32,
    /// On-screen times Windows reported as earlier than the present call.
    stats_before_submit: u64,
    /// How Windows showed the frames (`Presenter::composition`): composed,
    /// overlay, directly, failed; and how many it didn't say for.
    shown_how: [u64; 4],
    shown_how_unknown: u64,
    encode: StatRing,
    network: StatRing,
    queue: StatRing,
    decode: StatRing,
    wait: StatRing,
    present: StatRing,
    total: StatRing,
    input: StatRing,
    interval: StatRing,
}

/// UI-thread state (the window procedure and the keyboard hook run there).
struct Ui {
    sh: Arc<Shared>,
    hwnd: HWND,
    fullscreen: bool,
    windowed_rect: RECT,
    dest: RECT,
    arrow: HCURSOR,
    host_cursor: Option<HCURSOR>,
    cursor_visible: bool,
    /// The host's pointer is held by a game (`CursorInfo::captured`).
    cursor_captured: bool,
    /// Game mouse is on now: raw input registered, pointer confined.
    relative: bool,
    cursor_gen: u32,
    cursor_shape: (u16, u16, u16, u16),
    rgba: Vec<u8>,
    dest_width: i32,
    ctrl: bool,
    alt: bool,
    shift: bool,
    buttons: u8,
    render_done: bool,
    notice: u8,
    /// The drop-down control bar, and when the pointer was last on it.
    bar: Option<Bar>,
    handle: Option<Handle>,
    stats_box: Option<StatsBox>,
    stats_seen: u32,
    /// The host notice the box is showing with the stats off.
    notice_shown: u8,
    bar_seen_us: u64,
    last_bar_status_us: u64,
    /// The clipboard thread (M5c), if sharing it.
    _clip: Option<super::clip::ClipSync>,
    /// The file-transfer line the box is showing ("" = none).
    files_shown: String,
    /// The host's sound, once it arrives (M4b step 3), and the A/V hold.
    player: Option<super::play::Player>,
    audio_floor_ms: f64,
    last_sync_us: u64,
    /// The sound's mode was sent to the host (v21; only when off).
    sound_sent: bool,
}

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
    /// The keyboard hook (re-installed every few seconds: Windows silently
    /// drops a low-level hook whose thread was once too slow to answer).
    static HOOK: std::cell::Cell<Option<HHOOK>> = const { std::cell::Cell::new(None) };
}

/// What the keyboard hook saw (for the report): key presses seen, sent,
/// skipped because another window was in front, skipped because the viewer
/// was busy.
static KEYS_SEEN: AtomicU32 = AtomicU32::new(0);
static KEYS_NOT_FRONT: AtomicU32 = AtomicU32::new(0);
static KEYS_BUSY: AtomicU32 = AtomicU32::new(0);
/// Key presses that came as window messages (the hook didn't take them).
static KEYS_WINDOW: AtomicU32 = AtomicU32::new(0);
/// The window that had the keys instead (class and title), for the report.
static KEYS_WENT_TO: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// "class \"title\"" of a window, for the report.
fn describe_window(h: HWND) -> String {
    let mut class = [0u16; 64];
    let mut title = [0u16; 64];
    unsafe {
        let n = GetClassNameW(h, &mut class) as usize;
        let t = GetWindowTextW(h, &mut title) as usize;
        format!(
            "{} \"{}\"",
            String::from_utf16_lossy(&class[..n]),
            String::from_utf16_lossy(&title[..t])
        )
    }
}

/// (Re-)installs the keyboard hook on this (the window's) thread. Only
/// while Glass is the app in front: Windows Defender quarantined m5-test13
/// and m4-test1 as `Behavior:Win32/CredentialAccess.A!ml` while the hook
/// stayed on in the background and was re-installed every 3 s, which is
/// what a keylogger does. Now it goes on when Glass comes to the front and
/// off when it leaves (WM_ACTIVATEAPP).
fn install_hook() {
    remove_hook();
    unsafe {
        let inst: Option<HINSTANCE> = GetModuleHandleW(None).ok().map(Into::into);
        if let Ok(h) = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), inst, 0) {
            HOOK.with(|c| c.set(Some(h)));
        }
    }
}

fn remove_hook() {
    if let Some(h) = HOOK.with(|c| c.take()) {
        unsafe {
            let _ = UnhookWindowsHookEx(h);
        }
    }
}

fn with_ui<R>(f: impl FnOnce(&mut Ui) -> R) -> Option<R> {
    UI.with(|u| u.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn line(name: &str, s: &Summary) -> String {
    format!(
        "  {name:<18} p50 {:>7.2} ms  p99 {:>7.2} ms  max {:>7.2} ms  sd {:>6.2} ms  (n={})",
        s.p50_us as f64 / 1e3,
        s.p99_us as f64 / 1e3,
        s.max_us as f64 / 1e3,
        s.stddev_us / 1e3,
        s.count
    )
}

fn span(later: u64, earlier: u64) -> u32 {
    later.saturating_sub(earlier).min(u32::MAX as u64) as u32
}

/// The monitor under the pointer: (full rect, work area, "WxH @ Hz", Hz).
fn monitor_at_pointer() -> (RECT, RECT, String, u16) {
    unsafe {
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        let _ = GetMonitorInfoW(mon, &mut info.monitorInfo as *mut MONITORINFO);
        let mut dm = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        let ok = EnumDisplaySettingsW(
            PCWSTR(info.szDevice.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut dm,
        )
        .as_bool();
        let desc = if ok {
            format!(
                "{}x{} @ {} Hz",
                dm.dmPelsWidth, dm.dmPelsHeight, dm.dmDisplayFrequency
            )
        } else {
            "unknown display".into()
        };
        let hz = if ok { dm.dmDisplayFrequency as u16 } else { 0 };
        (
            info.monitorInfo.rcMonitor,
            info.monitorInfo.rcWork,
            desc,
            hz,
        )
    }
}

fn client_size(hwnd: HWND) -> (u32, u32) {
    let mut r = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut r);
    }
    (
        (r.right - r.left).max(1) as u32,
        (r.bottom - r.top).max(1) as u32,
    )
}

/// Shows `client` until it ends; returns the report and the view mode last
/// asked for (to remember for this host).
pub fn run(client: Client, prep: Prepared, opts: Options, banner: &str) -> Res<(String, u8)> {
    // The keyboard counters are for this session only.
    for c in [&KEYS_SEEN, &KEYS_NOT_FRONT, &KEYS_BUSY, &KEYS_WINDOW] {
        c.store(0, Ordering::Relaxed);
    }
    KEYS_WENT_TO
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    let Prepared {
        gpu,
        hello,
        monitor: (mon, work, display),
    } = prep;
    let started = clock::now_us();
    let client_os = client.host_os();
    // Saved tuning (`glass-cli tune`, m5-test140), under any trial's own.
    glass_core::tuning::apply(&client);
    if opts.scorecard {
        // A tone on the host, so the sound part is a real one.
        client.send_tune(glass_core::protocol::TUNE_TEST_SOUND, 1);
    }
    if opts.sound_auto {
        client.set_audio_buffer(glass_core::audio::BUFFER_AUTO);
    } else {
        client.set_audio_steady(opts.sound_steady);
    }
    // Only when chosen: off leaves a `--try nackwait` trial as it is.
    match opts.wifi_pauses {
        1 => client.set_wait_out_pauses(true),
        2 => client.set_compare_pauses(),
        _ => {}
    }
    let sh = Arc::new(Shared {
        wifi: super::wlan::WifiWatch::start(),
        client,
        can_444: AtomicBool::new(hello.caps & CAP_HEVC_444 != 0),
        want_444: AtomicBool::new(opts.full_colour),
        mode: AtomicU8::new(hello.mode),
        stop: AtomicBool::new(false),
        reason: Mutex::new(None),
        size: AtomicU64::new(0),
        show_stats: AtomicBool::new(false),
        stats_text: Mutex::new(String::new()),
        stats_gen: AtomicU32::new(0),
        keys_sent: AtomicU32::new(0),
        picture_us: AtomicU32::new(0),
        sound_output_ms: AtomicU32::new(0),
        sound_problem: Mutex::new(None),
        sound_period_us: AtomicU32::new(0),
        sound_low_note: Mutex::new(None),
        sound_on: AtomicBool::new(load_sound_pref().0),
        volume: AtomicU32::new(load_sound_pref().1),
        sound_on_host: opts.sound_on_host,
        // The scorecard's test tone is measured, not heard (and over
        // loopback this PC's output is what the host captures).
        gain: Arc::new(AtomicU32::new({
            let (on, vol) = load_sound_pref();
            (if on && !opts.scorecard {
                vol as f32 / 100.0
            } else {
                0.0
            })
            .to_bits()
        })),
        av: Mutex::new([0.0, 0.0, f64::MAX, f64::MIN, 0.0]),
        clipboard: opts.clipboard,
        hook: opts.hook_shortcuts,
        game_mouse: AtomicBool::new(opts.game_mouse),
        scorecard: opts.scorecard,
        photos: opts.photos.clone(),
        screen_hz: hello.refresh_hz as u32,
        frame_cap: AtomicU32::new(0),
        variable_refresh: opts.variable_refresh,
        pace: opts.pace,
        rule: opts.rule.unwrap_or(if client_os == HOST_OS_MAC {
            PcModifierRule::PcStyle
        } else {
            PcModifierRule::MacStyle
        }),
    });

    let hwnd = unsafe { create_window(&sh, mon, work, !opts.windowed)? };
    let (w, h) = client_size(hwnd);
    sh.size
        .store((w as u64) << 32 | h as u64, Ordering::Relaxed);

    let report = Arc::new(Mutex::new(Report::default()));
    // The results so far, rewritten every 10 s while the session is on, so
    // an abrupt end still leaves them (m4-test1).
    let head = Arc::new(ReportHead {
        banner: banner.to_string(),
        gpu: gpu.name.clone(),
        display: display.clone(),
        hello,
        started,
        test_id: opts.test_id,
    });
    let log = Arc::new(super::slog::SessionLog::start("viewer"));
    let render = {
        let sh = sh.clone();
        let report = report.clone();
        let (head, log) = (head.clone(), log.clone());
        let device = gpu.device.clone();
        let raw = hwnd.0 as isize;
        let seconds = opts.seconds;
        std::thread::spawn(move || {
            let hwnd = HWND(raw as *mut _);
            let mut r = Report::default();
            let running = |r: &Report| {
                log.write(&session_report(
                    &sh,
                    r,
                    &head,
                    "still on; written every 10 s",
                ))
            };
            if let Err(e) = render_loop(&sh, &device, hwnd, &mut r, seconds, &running) {
                sh.end(&format!("error: {e}"));
            }
            *report.lock().unwrap_or_else(|e| e.into_inner()) = r;
            sh.stop.store(true, Ordering::Relaxed);
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_RENDER_DONE, WPARAM(0), LPARAM(0));
            }
        })
    };

    // Keyboard hook, if chosen: Windows' own shortcuts go to the host while
    // our window is in front (it was just shown in front; after that
    // WM_ACTIVATEAPP). Without it, the window's own keys go (all but Win,
    // Alt+Tab, Ctrl+Esc and the like: the bar's Keys menu sends those).
    if sh.hook {
        install_hook();
    }
    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    remove_hook();
    let _ = render.join();
    let host_cursor = UI
        .with(|u| u.borrow_mut().take())
        .and_then(|u| u.host_cursor);
    if let Some(c) = host_cursor {
        unsafe {
            let _ = DestroyCursor(c);
        }
    }

    let reason = sh
        .reason
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_else(|| "viewer closed".into());
    let r = report.lock().unwrap_or_else(|e| e.into_inner());
    let out = session_report(&sh, &r, &head, &format!("ended: {reason}"));
    log.write(&out);
    Ok((out, sh.mode.load(Ordering::Relaxed)))
}

/// What a session's results say about the viewer, besides its stats.
struct ReportHead {
    banner: String,
    gpu: String,
    display: String,
    hello: ViewerHello,
    started: u64,
    test_id: Option<u32>,
}

/// The session's results so far (at the end, or for the running log).
fn session_report(sh: &Shared, r: &Report, head: &ReportHead, reason: &str) -> String {
    let secs = (clock::now_us() - head.started) as f64 / 1e6;
    let st = sh.client.stats();
    let host = sh.client.host();
    let info = sh.client.info();
    let mut out = String::new();
    use std::fmt::Write;
    let _ = writeln!(out, "{}", head.banner);
    let _ = writeln!(out, "PC: {} | display {}", head.gpu, head.display);
    let _ = writeln!(
        out,
        "Live: {} {}:{} (paired, encrypted)  {}x{} @ {} Hz HEVC {}, {secs:.1} s ({reason})",
        sh.client.peer().name,
        host.ip(),
        host.port(),
        info.width,
        info.height,
        info.fps,
        if info.chroma == 1 { "4:4:4" } else { "4:2:0" }
    );
    if let Some(id) = head.test_id {
        let _ = writeln!(out, "  test {id}: started from another machine (ADR 0038)");
    }
    if let Some(s) = &r.scorecard {
        out.push_str(s);
    }
    let _ = writeln!(
        out,
        "  received {} frames ({:.1} fps), presented {} ({:.1} fps), superseded {}, decode errors {}, decoder restarts (stuck without pictures) {}",
        r.frames,
        r.frames as f64 / secs,
        r.presented,
        r.presented as f64 / secs,
        r.superseded,
        r.decode_errors,
        r.decoder_resets
    );
    let rfi = sh.client.rfi_recoveries();
    if rfi > 0 {
        let _ = writeln!(
            out,
            "  losses recovered without a keyframe (reference invalidation): {rfi}"
        );
    }
    if r.pace_sent > 0 {
        let _ = writeln!(
            out,
            "  send timing: locked to this screen ({:.3} Hz measured; {} adjustments, {:+.1} ms in all)",
            1e9 / r.pace_period_ns.max(1) as f64,
            r.pace_sent,
            r.pace_total_us as f64 / 1000.0
        );
    }
    let _ = writeln!(
        out,
        "  variable refresh: {}",
        match r.vrr {
            None => "off (Settings)",
            Some(true) =>
                "in use (frames shown as they arrive, full screen, with G-Sync/FreeSync on)",
            Some(false) => "asked for, but this graphics setup can't present for it",
        }
    );
    for (name, m) in [("4:2:0", r.by_mode[0]), ("4:4:4", r.by_mode[1])] {
        if m.decoded > 0 {
            let _ = writeln!(
                out,
                "  in {name}: decoded {}, shown {} | shown after dropping 2+ at once: {} (most at once {})",
                m.decoded, m.shown, m.bursts, m.most_dropped
            );
        }
    }
    let _ = writeln!(
        out,
        "  packets {} | lost frames {} | skipped {} | late {} | dup {} | bad {} | rejected {} | queue full {} | keyframe requests {}",
        st.rx.packets,
        st.rx.frames_lost,
        st.rx.frames_skipped,
        st.rx.late,
        st.rx.duplicates,
        st.rx.bad,
        st.crypto_bad + st.crypto_replayed,
        st.queue_full,
        st.keyframe_requests
    );
    let _ = writeln!(
        out,
        "  FEC (M4): rebuilt {} lost packets in {} frames | NACK: {} asks, {} packets resent, {} frames saved, {} completed after an ask | Wi-Fi pauses waited out: {} ({}) | packet loss seen {:.2}% | hitches after a loss: {} (avg {:.0} ms, max {:.0} ms)",
        st.rx.recovered,
        st.rx.frames_recovered,
        st.rx.nacks,
        st.rx.resent,
        st.rx.frames_nacked,
        st.rx.asked_completed,
        st.rx.pause_waits,
        match sh.client.trial(glass_core::protocol::TUNE_NACK_WAIT) {
            Some(1) => "waiting them out",
            Some(2) => "comparing both",
            _ => "giving up quickly",
        },
        st.rx.data_missing as f64 * 100.0 / st.rx.data_expected.max(1) as f64,
        st.rx.recoveries,
        st.rx.recovery_us_total as f64 / st.rx.recoveries.max(1) as f64 / 1e3,
        st.rx.recovery_us_max as f64 / 1e3
    );
    if let Some(l) = sh.client.pause_ab_line() {
        let _ = writeln!(out, "  {l}");
    }
    let _ = writeln!(
        out,
        "  network (M4): input marked for Wi-Fi priority: {} | keep-awakes sent {}",
        super::qos_word(st.qos),
        st.keepalives
    );
    let _ = writeln!(
        out,
        "  {}",
        glass_core::spikes::describe(&sh.client.spikes())
    );
    let _ = writeln!(out, "  {}", sh.wifi.line());
    let _ = writeln!(
        out,
        "  rate control (M5): {} | backed off {} times{}",
        if st.video_limit_bps == 0 {
            "no limit now".to_string()
        } else {
            format!("limit {:.1} Mbps now", st.video_limit_bps as f64 / 1e6)
        },
        st.video_backoffs,
        if st.video_lowest_bps > 0 {
            format!(", lowest {:.1} Mbps", st.video_lowest_bps as f64 / 1e6)
        } else {
            String::new()
        }
    );
    let played = match sh
        .sound_problem
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
    {
        Some(e) => format!("not played here: {e}"),
        None => match sh.sound_output_ms.load(Ordering::Relaxed) {
            0 => "none came".to_string(),
            ms => match sh.sound_period_us.load(Ordering::Relaxed) {
                0 => match sh
                    .sound_low_note
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
                {
                    Some(n) => format!(
                        "played here, the output's own delay {ms} ms (low-latency mode: {n})"
                    ),
                    None => format!("played here, the output's own delay {ms} ms"),
                },
                p => format!(
                    "played here, the output's own delay {ms} ms (low-latency period {:.1} ms)",
                    p as f64 / 1e3
                ),
            },
        },
    };
    let _ = writeln!(
        out,
        "  {} | {played}",
        glass_core::audio::describe(&sh.client.audio_stats())
    );
    // Sound against picture (v21: as the Mac viewer says it), over the
    // session, from capture on the host to the speakers and the screen.
    let av = *sh.av.lock().unwrap_or_else(|e| e.into_inner());
    if av[1] > 0.0 {
        let d = av[0] / av[1];
        let _ = writeln!(
            out,
            "  A/V (M4b): sound {:.0} ms {} the picture on average ({:+.0} to {:+.0} ms over {} s) | sound queued here {:.0} ms on average",
            d.abs(),
            if d >= 0.0 { "behind" } else { "ahead of" },
            av[2],
            av[3],
            av[1],
            av[4] / av[1]
        );
    }
    let on = sh.sound_on.load(Ordering::Relaxed);
    let _ = writeln!(
        out,
        "  sound here (v21): {}",
        match (on, sh.sound_on_host) {
            (true, _) => format!("on, volume {}%", sh.volume.load(Ordering::Relaxed)),
            (false, false) => "off (silent on both)".into(),
            (false, true) => "off here, played on the host".into(),
        }
    );
    let _ = writeln!(
        out,
        "  bitrate {:.1} Mbps avg | clock sync {} (best RTT {:.2} ms, last {:.2} ms)",
        r.bytes as f64 * 8.0 / secs / 1e6,
        if st.clock_valid { "ok" } else { "NOT SYNCED" },
        st.clock_rtt_us as f64 / 1e3,
        st.last_rtt_us as f64 / 1e3
    );
    let _ = writeln!(
        out,
        "  input: {} events in {} packets | keyboard: {} presses via the window, {} seen by the hook, {} sent, {} with another window in front{}, {} while busy | keys {}",
        st.input_events,
        st.input_packets,
        KEYS_WINDOW.load(Ordering::Relaxed),
        KEYS_SEEN.load(Ordering::Relaxed),
        sh.keys_sent.load(Ordering::Relaxed),
        KEYS_NOT_FRONT.load(Ordering::Relaxed),
        {
            let w = KEYS_WENT_TO.lock().unwrap_or_else(|e| e.into_inner());
            if w.is_empty() {
                String::new()
            } else {
                format!(" ({w})")
            }
        },
        KEYS_BUSY.load(Ordering::Relaxed),
        match sh.rule {
            PcModifierRule::PcStyle => "PC-style (Ctrl -> Cmd, Win -> Ctrl)",
            PcModifierRule::MacStyle => "as labelled (Ctrl -> Ctrl, Win -> Cmd)",
        }
    );
    let _ = writeln!(
        out,
        "  clipboard: {}",
        if sh.clipboard {
            super::clip::summary(&sh.client.clip_progress(), "host")
        } else {
            "off".to_string()
        }
    );
    let _ = writeln!(
        out,
        "  shown: {} | 4:4:4 decode on this PC: {} | present timing: {}",
        r.views.join(" -> "),
        if head.hello.caps & CAP_HEVC_444 == 0 {
            "no"
        } else if sh.can_444.load(Ordering::Relaxed) {
            "yes (NVDEC)"
        } else {
            "failed"
        },
        if !r.exact_present {
            "estimated (no frame statistics)".to_string()
        } else if r.stats_before_submit > 0 {
            format!(
                "DXGI frame statistics ({} of {} implausible, counted as the present call)",
                r.stats_before_submit, r.presented
            )
        } else {
            "DXGI frame statistics".to_string()
        }
    );
    // Composed frames reach the screen a refresh or more later than direct
    // ones, and miss more refreshes: say which it was (8 Dec: the same
    // build ran 9 or 270 late per 1000 as Windows chose).
    let known: u64 = r.shown_how.iter().sum();
    if known > 0 {
        let pc = |n: u64| n * 100 / known;
        let _ = writeln!(
            out,
            "  shown by Windows: directly (independent flip) {}%, hardware overlay {}%, composed with the desktop {}%{}{}",
            pc(r.shown_how[2]),
            pc(r.shown_how[1]),
            pc(r.shown_how[0]),
            if r.shown_how[3] > 0 {
                format!(", composition failed {}", r.shown_how[3])
            } else {
                String::new()
            },
            if r.shown_how_unknown > 0 {
                format!(" ({} frames unknown)", r.shown_how_unknown)
            } else {
                String::new()
            }
        );
    } else if r.shown_how_unknown > 0 {
        let _ = writeln!(out, "  shown by Windows: not reported");
    }
    if let Some(e) = &r.last_error {
        let _ = writeln!(out, "  last decode error: {e}");
    }
    for (name, s) in [
        ("encode (host)", &r.encode),
        ("network", &r.network),
        ("queue", &r.queue),
        ("decode", &r.decode),
        ("wait for refresh", &r.wait),
        ("present", &r.present),
        ("capture -> screen", &r.total),
        ("input -> screen", &r.input),
        ("present interval", &r.interval),
    ] {
        let _ = writeln!(out, "{}", line(name, &s.summary()));
    }
    out
}

/// The decoder for the current stream: D3D11VA (4:2:0), or NVDEC (4:4:4).
enum Dec {
    Hw(Decoder),
    Nv(CudaDecoder),
}

enum Pic {
    Hw(Picture),
    Nv(Planar),
}

/// A decoded picture's luma copied back from the GPU (the scorecard, ADR
/// 0033): `width` bytes a row into `out`; returns the width.
fn read_luma(
    device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
    pic: &Pic,
    staging: &mut Option<(ID3D11Texture2D, D3D11_TEXTURE2D_DESC)>,
    out: &mut Vec<u8>,
) -> Res<u32> {
    use windows::core::Interface;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_USAGE_STAGING,
    };
    let (tex, index, w, h) = match pic {
        Pic::Hw(p) => (p.texture.clone(), p.index, p.width, p.height),
        Pic::Nv(p) => {
            let r = unsafe { p.planes[0].GetResource()? };
            (r.cast::<ID3D11Texture2D>()?, 0, p.width, p.height)
        }
    };
    let mut d = D3D11_TEXTURE2D_DESC::default();
    unsafe { tex.GetDesc(&mut d) };
    let want = D3D11_TEXTURE2D_DESC {
        ArraySize: 1,
        MipLevels: 1,
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
        ..d
    };
    let same = staging.as_ref().is_some_and(|(_, s)| {
        (s.Width, s.Height, s.Format) == (want.Width, want.Height, want.Format)
    });
    if !same {
        let mut t = None;
        unsafe { device.CreateTexture2D(&want, None, Some(&mut t))? };
        *staging = Some((t.ok_or("no staging texture")?, want));
    }
    let Some((st, _)) = staging.as_ref() else {
        return Err("no staging texture".into());
    };
    let (w, h) = (w.min(d.Width), h.min(d.Height));
    unsafe {
        let ctx = device.GetImmediateContext()?;
        ctx.CopySubresourceRegion(st, 0, 0, 0, 0, &tex, index * d.MipLevels.max(1), None);
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(st, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
        out.clear();
        for y in 0..h as usize {
            let row = std::slice::from_raw_parts(
                (m.pData as *const u8).add(y * m.RowPitch as usize),
                w as usize,
            );
            out.extend_from_slice(row);
        }
        ctx.Unmap(st, 0);
    }
    Ok(w)
}

/// Rates for the on-screen stats, over the last second or so.
#[derive(Default)]
struct Rates {
    t: u64,
    frames: u64,
    presented: u64,
    bytes: u64,
    rx: f64,
    shown: f64,
    mbps: f64,
}

/// The on-screen stats text (the same lines as the Mac viewer's).
fn overlay_text(
    sh: &Shared,
    r: &Report,
    info: &glass_core::protocol::StreamInfo,
    dec: &Dec,
    rates: &mut Rates,
    now: u64,
) -> String {
    let c = &sh.client;
    let st = c.stats();
    if rates.t == 0 || now.saturating_sub(rates.t) >= 1_000_000 {
        if rates.t != 0 {
            let s = (now - rates.t) as f64 / 1e6;
            rates.rx = (r.frames - rates.frames) as f64 / s;
            rates.shown = (r.presented - rates.presented) as f64 / s;
            rates.mbps = (r.bytes - rates.bytes) as f64 * 8.0 / s / 1e6;
        }
        rates.t = now;
        rates.frames = r.frames;
        rates.presented = r.presented;
        rates.bytes = r.bytes;
    }
    let p50 = |s: &StatRing| {
        let x = s.summary();
        if x.count == 0 {
            "-".to_string()
        } else {
            format!("{:.1}", x.p50_us as f64 / 1e3)
        }
    };
    let both = |s: &StatRing| {
        let x = s.summary();
        (x.count > 0).then(|| {
            format!(
                "p50 {:.1}  p99 {:.1} ms",
                x.p50_us as f64 / 1e3,
                x.p99_us as f64 / 1e3
            )
        })
    };
    let mut lines = Vec::with_capacity(8);
    if st.host_notice != NOTICE_NONE {
        lines.push("\u{26A0} The host isn't taking input right now (see the host).".to_string());
    }
    lines.push(format!(
        "Glass  {}  {}  up to {} Hz",
        c.peer().name,
        view_line(info, dec),
        info.fps
    ));
    lines.push(format!(
        "shown {:.0} fps  received {:.0} fps  {:.1} Mbps",
        rates.shown, rates.rx, rates.mbps
    ));
    lines.push(format!(
        "capture \u{2192} screen  {}",
        both(&r.total).unwrap_or_else(|| if st.clock_valid {
            "(waiting for frames)".into()
        } else {
            "(syncing clocks \u{2026})".into()
        })
    ));
    lines.push(format!(
        "input \u{2192} screen    {}",
        both(&r.input).unwrap_or_else(|| "(move or type to measure)".into())
    ));
    lines.push(format!(
        "  encode {} | network {} | queue {} | decode {} | wait {} | present {}   (p50 ms)",
        p50(&r.encode),
        p50(&r.network),
        p50(&r.queue),
        p50(&r.decode),
        p50(&r.wait),
        p50(&r.present)
    ));
    lines.push(format!(
        "lost {}  skipped {}  keyframe req {}  decode err {}  RTT {:.1} ms",
        st.rx.frames_lost,
        st.rx.frames_skipped,
        st.keyframe_requests,
        r.decode_errors,
        st.last_rtt_us as f64 / 1e3
    ));
    lines.push("Ctrl+Alt+Shift+S hide stats \u{00B7} +F full screen \u{00B7} +M game mouse \u{00B7} +Q disconnect".into());
    lines.join("\n")
}

/// What a host notice means, for the viewer's screen.
/// "Sending files to “QUIETPC” … 45%" while files are on their way.
fn files_line(p: &glass_core::clipboard::ClipProgress, host: &str) -> Option<String> {
    let mb = |b: u64| b as f64 / 1e6;
    let (verb, done, total) = if p.out_total > 0 && p.out_done < p.out_total {
        ("Sending files to", p.out_done, p.out_total)
    } else if p.in_total > 0 && p.in_done < p.in_total {
        ("Receiving files from", p.in_done, p.in_total)
    } else {
        return None;
    };
    Some(format!(
        "{verb} \u{201C}{host}\u{201D} \u{2026} {}%  ({:.1} of {:.1} MB)\nThe paste finishes once they're all there.",
        done * 100 / total,
        mb(done),
        mb(total)
    ))
}

fn notice_text(code: u8, host: &str) -> String {
    match code {
        glass_core::protocol::NOTICE_INPUT_BLOCKED_ELEVATED => format!(
            "\u{26A0} \u{201C}{host}\u{201D} is ignoring the mouse and keyboard: a program running as\nadministrator is in front. Click another window there, or restart Glass on it as administrator."
        ),
        glass_core::protocol::NOTICE_SAS_NEEDS_POLICY => format!(
            "\u{26A0} \u{201C}{host}\u{201D} didn't allow Ctrl+Alt+Del from here. On that PC, as administrator,\nset the policy (gpedit.msc) Windows Logon Options > Disable or enable software\nSecure Attention Sequence to Enabled, with Services."
        ),
        _ => format!(
            "\u{26A0} \u{201C}{host}\u{201D} is locked or showing a Windows security prompt.\nGlass can't show or control that screen yet: unlock it at the PC itself."
        ),
    }
}

/// Whether the on-screen stats are on, kept between sessions.
fn view_line(info: &glass_core::protocol::StreamInfo, dec: &Dec) -> String {
    format!(
        "{} {}x{} {} ({})",
        match info.mode {
            0 => "host's screen",
            MODE_FIT => "fit",
            MODE_FIT_MORE_SPACE => "fit, more space",
            _ => "fit, larger",
        },
        info.width,
        info.height,
        if info.chroma == CHROMA_444 {
            "4:4:4"
        } else {
            "4:2:0"
        },
        match dec {
            Dec::Hw(_) => "D3D11VA",
            Dec::Nv(_) => "NVDEC",
        }
    )
}

/// A present waiting for its on-screen time.
#[derive(Clone, Copy)]
struct Pending {
    id: u32,
    submit: u64,
    capture: u64,
    input_seq: u32,
}

fn render_loop(
    sh: &Shared,
    device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
    hwnd: HWND,
    r: &mut Report,
    seconds: Option<f64>,
    running: &dyn Fn(&Report),
) -> Res<()> {
    let c = &sh.client;
    let make = |info: &glass_core::protocol::StreamInfo| -> Res<Dec> {
        Ok(if info.chroma == CHROMA_444 {
            Dec::Nv(CudaDecoder::new(device)?)
        } else {
            Dec::Hw(Decoder::new(device)?)
        })
    };
    let mut info = c.info();
    let mut seen_changes = c.info_changes();
    let mut dec = make(&info)?;
    r.views.push(view_line(&info, &dec));
    let mut errors_in_row = 0u32;
    // Frames the decoder took without a picture since its last one: past
    // `STUCK_FRAMES` it's started again and the host asked for a keyframe
    // (m5-test50, the Mac in 4:4:4: the decoder stopped returning pictures
    // after 6144 frames, no error, while frames kept coming and the screen
    // stood still).
    let mut no_picture = 0u32;
    const STUCK_FRAMES: u32 = 60;
    let size = sh.size.load(Ordering::Relaxed);
    let mut pres = Presenter::new(
        device,
        hwnd,
        ((size >> 32) as u32, size as u32),
        sh.variable_refresh,
        sh.screen_hz,
    )?;
    r.vrr = sh.variable_refresh.then(|| pres.variable_refresh());
    // Send timing locked to this screen (v20; not needed with variable
    // refresh, where each frame is shown as it comes).
    let mut lock = glass_core::phaselock::PhaseLock::new(sh.screen_hz);
    let mut pending: VecDeque<Pending> = VecDeque::with_capacity(16);
    let mut last_shown = 0u64;
    let mut last_input = 0u32;
    let mut stats_failures = 0u32;
    let end = seconds.map(|s| clock::now_us() + (s * 1e6) as u64);
    let mut next_stats = 0u64;
    let mut next_picture = 0u64;
    let mut next_log = 0u64;
    let mut rates = Rates::default();
    // Frames that queued up while the window and decoder were being made
    // are stale: drop them and start from a fresh keyframe.
    while let Wait::Frame(..) = c.wait_frame(Duration::ZERO) {
        c.release_frame();
    }
    c.request_keyframe();

    // Records one present once its on-screen time is known.
    let mut record = |r: &mut Report,
                      sc: &mut Option<Scorecard>,
                      p: Pending,
                      shown: u64,
                      last_shown: &mut u64| {
        r.present.push(span(shown, p.submit));
        if p.capture > 0 {
            r.total.push(span(shown, p.capture));
        }
        if *last_shown > 0 {
            r.interval.push(span(shown, *last_shown));
        }
        *last_shown = shown;
        let mut answered = None;
        if p.input_seq != 0 && p.input_seq != last_input {
            if let Some(sent) = c.input_sent_at(p.input_seq) {
                r.input.push(span(shown, sent));
                last_input = p.input_seq;
                answered = Some(sent);
            }
        }
        if let Some(s) = sc.as_mut() {
            s.presented(p.capture, shown, answered);
        }
    };
    let mut sc: Option<Scorecard> = None;
    let mut photos = sh.photos.clone().map(glass_core::phototest::PhotoTest::new);
    // It starts once the picture is coming.
    let mut photos_from = clock::now_us() + 3_000_000;
    // The viewer's own photos go to the host first (the session's file
    // copy); the test starts once they're there (a host before m5-test133
    // doesn't take them: given up on after a minute).
    let mut uploading: Option<u64> = None;
    if let Some((glass_core::phototest::Source::Own(files), _)) = &sh.photos {
        c.send_files(files.clone());
        uploading = Some(clock::now_us());
    }
    let mut staging: Option<(ID3D11Texture2D, D3D11_TEXTURE2D_DESC)> = None;
    let mut luma: Vec<u8> = Vec::new();
    let sc_deadline = clock::now_us() + 20_000_000;

    while !sh.stop.load(Ordering::Relaxed) {
        let size = sh.size.load(Ordering::Relaxed);
        pres.resize(((size >> 32) as u32, size as u32))?;
        if sh.scorecard {
            let info = c.info();
            let fits = sc.as_ref().is_some_and(|s| {
                (s.scene.width, s.scene.height) == (info.width as u32, info.height as u32)
            });
            if sc.as_ref().is_none_or(|s| !fits && !s.is_started()) {
                sc = Some(Scorecard::new(
                    info.width as u32,
                    info.height as u32,
                    info.fps as u32,
                ));
            }
            let now = clock::now_us();
            if let Some(s) = sc.as_mut() {
                if let Some(down) = s.input_due(now) {
                    c.input_key(glass_core::scorecard::DELAY_KEY, down);
                }
                let clip = c.clip_link();
                s.step_files(&clip, now, &|mb| {
                    c.send_tune(glass_core::protocol::TUNE_FILE_TEST_MB, mb)
                });
                let what = format!(
                    "{} from {}",
                    if info.chroma == CHROMA_444 {
                        "HEVC 4:4:4"
                    } else {
                        "HEVC 4:2:0"
                    },
                    c.peer().name
                );
                if s.finished(now) || (!s.is_started() && now > sc_deadline) {
                    let text = s.report(&what);
                    print!("{text}");
                    r.scorecard = Some(text);
                    sh.end("scorecard done");
                    break;
                }
            }
        }
        if let (Some(since), Some(_)) = (uploading, photos.as_ref()) {
            let now = clock::now_us();
            let pr = c.clip_progress();
            if pr.out_total > 0 && pr.out_done >= pr.out_total {
                println!(
                    "photos: {} MB sent to the host in {:.1} s",
                    pr.out_total / 1_000_000,
                    (now - since) as f64 / 1e6
                );
                uploading = None;
                photos_from = now + 1_000_000;
            } else if now - since > 60_000_000 {
                sh.end("the host didn't take the photos (it needs m5-test133 or later)");
                break;
            } else {
                photos_from = u64::MAX;
            }
        }
        if let Some(p) = photos.as_mut() {
            let now = clock::now_us();
            if now >= photos_from {
                for a in p.step(now) {
                    match a {
                        glass_core::phototest::Action::Key(k, down) => c.input_key(k, down),
                        glass_core::phototest::Action::Tune(k, v) => c.send_tune(k, v),
                    }
                }
                if p.finished(now) {
                    let text = p.report();
                    print!("{text}");
                    r.scorecard = Some(text);
                    sh.end("photo test done");
                    break;
                }
            }
        }
        if end.is_some_and(|e| clock::now_us() >= e) {
            sh.end("--seconds elapsed");
            break;
        }

        // The host changed the stream (view mode, size, chroma).
        if c.info_changes() != seen_changes {
            seen_changes = c.info_changes();
            let new = c.info();
            // A new decoder for every change: NVDEC can't grow past the
            // size it was opened at (m3c-test3: 2560x1440 -> 2940x1912 failed).
            let size_changed = new.width != info.width || new.height != info.height;
            if size_changed
                || new.chroma != info.chroma
                || matches!(dec, Dec::Nv(_)) != (new.chroma == CHROMA_444)
            {
                match make(&new) {
                    Ok(d) => dec = d,
                    Err(e) => {
                        // Can't decode 4:4:4 here after all: ask for 4:2:0.
                        r.last_error = Some(e.to_string());
                        sh.can_444.store(false, Ordering::Relaxed);
                        c.set_mode(sh.mode.load(Ordering::Relaxed), false);
                    }
                }
            }
            info = new;
            r.views.push(view_line(&info, &dec));
            errors_in_row = 0;
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_STREAM_CHANGED, WPARAM(0), LPARAM(0));
            }
        }

        // Decode what's waiting; show the newest picture, but at least once
        // a refresh: 4:4:4 decodes wait for the GPU, and with frames coming
        // as fast as one decodes the queue never emptied, so up to 57 went
        // by unshown and card animations vanished (m5-test32: 209 such
        // bursts in 4:4:4, 12 in 4:2:0). The rest wait in the queue.
        let mut newest: Option<(Pic, u64, u32)> = None;
        let mut dropped = 0u64;
        let mut timeout = Duration::from_millis(20);
        let drain_start = clock::now_us();
        let refresh_us = 1_000_000 / info.fps.max(30) as u64;
        loop {
            if newest.is_some() && clock::now_us().saturating_sub(drain_start) >= refresh_us {
                break;
            }
            match c.wait_frame(timeout) {
                Wait::Frame(meta, data) => {
                    let t0 = clock::now_us();
                    r.frames += 1;
                    r.bytes += data.len() as u64;
                    r.encode.push(meta.encode_us);
                    r.queue.push(span(t0, meta.last_packet_us));
                    let capture = c.host_to_local(meta.capture_ts_us).unwrap_or(0);
                    if capture > 0 {
                        let net = span(meta.last_packet_us, capture + meta.encode_us as u64);
                        r.network.push(net);
                        if let Some(s) = sc.as_mut() {
                            s.frame_times(capture, meta.encode_us, net);
                        }
                    }
                    let res = match &mut dec {
                        Dec::Hw(d) => d.decode(data).map(|p| p.map(Pic::Hw)),
                        Dec::Nv(d) => d.decode(data).map(|p| p.map(Pic::Nv)),
                    };
                    c.release_frame();
                    r.decode.push(span(clock::now_us(), t0));
                    match res {
                        Ok(Some(pic)) => {
                            errors_in_row = 0;
                            no_picture = 0;
                            if let Some(p) =
                                photos.as_mut().filter(|p| p.wants_picture(clock::now_us()))
                            {
                                if let Ok(w) = read_luma(device, &pic, &mut staging, &mut luma) {
                                    p.picture(clock::now_us(), &luma, w as usize);
                                }
                            }
                            if let Some(s) = sc.as_mut().filter(|s| s.wants_picture(capture)) {
                                if let Ok(w) = read_luma(device, &pic, &mut staging, &mut luma) {
                                    if w == s.scene.width {
                                        s.picture(capture, &luma, w as usize);
                                    }
                                }
                            }
                            if newest.is_some() {
                                r.superseded += 1;
                                dropped += 1;
                            }
                            r.by_mode[(info.chroma == CHROMA_444) as usize].decoded += 1;
                            newest = Some((pic, capture, meta.input_seq));
                        }
                        Ok(None) => {
                            no_picture += 1;
                            if no_picture >= STUCK_FRAMES {
                                no_picture = 0;
                                if let Ok(d) = make(&info) {
                                    dec = d;
                                    r.decoder_resets += 1;
                                    r.last_error = Some(format!(
                                        "the decoder took {STUCK_FRAMES} frames without a picture: started again"
                                    ));
                                    c.request_keyframe();
                                }
                            }
                        }
                        Err(e) => {
                            r.decode_errors += 1;
                            r.last_error = Some(e.to_string());
                            c.request_keyframe();
                            errors_in_row += 1;
                            if errors_in_row == 30 && matches!(dec, Dec::Nv(_)) {
                                // 4:4:4 keeps failing here: ask for 4:2:0.
                                sh.can_444.store(false, Ordering::Relaxed);
                                c.set_mode(sh.mode.load(Ordering::Relaxed), false);
                            }
                        }
                    }
                    timeout = Duration::ZERO;
                }
                Wait::Timeout => break,
                Wait::Disconnected => {
                    if c.host_said_bye() {
                        sh.end("the host ended the session");
                    } else {
                        // Why, for the results: the drop at 13:36 on
                        // 2026-12-01 said nothing more (v21).
                        sh.end(&match c.end_reason() {
                            w if w.is_empty() => "the connection to the host dropped".to_string(),
                            w => format!("the connection to the host dropped: {w}"),
                        });
                    }
                    break;
                }
            }
        }

        if let Some((pic, capture, input_seq)) = newest {
            let m = &mut r.by_mode[(info.chroma == CHROMA_444) as usize];
            m.shown += 1;
            if dropped >= 2 {
                m.bursts += 1;
                m.most_dropped = m.most_dropped.max(dropped);
            }
            r.wait.push(pres.wait_ready(100) as u32);
            match &pic {
                Pic::Hw(p) => pres.draw(p)?,
                Pic::Nv(p) => pres.draw_planar(p)?,
            }
            let submit = clock::now_us();
            let id = pres.present()?;
            r.presented += 1;
            if pending.len() == pending.capacity() {
                pending.pop_front();
            }
            pending.push_back(Pending {
                id,
                submit,
                capture,
                input_seq,
            });
        }

        // The on-screen stats, four times a second while they're shown.
        let now = clock::now_us();
        // The picture's delay, once a second, for the sound to follow.
        if now >= next_picture {
            next_picture = now + 1_000_000;
            let t = r.total.summary();
            if t.count > 30 {
                sh.picture_us.store(t.p50_us, Ordering::Relaxed);
            }
        }
        if now >= next_log {
            next_log = now + super::slog::EVERY_US;
            running(r);
        }
        if now >= next_stats && sh.show_stats.load(Ordering::Relaxed) {
            next_stats = now + 250_000;
            let text = overlay_text(sh, r, &info, &dec, &mut rates, now);
            *sh.stats_text.lock().unwrap_or_else(|e| e.into_inner()) = text;
            sh.stats_gen.fetch_add(1, Ordering::Relaxed);
        }

        // Resolve on-screen times.
        match pres.displayed() {
            Some((count, shown, refreshes)) => {
                r.exact_present = true;
                lock.refresh(refreshes, shown);
                while let Some(p) = pending.front().copied() {
                    if p.id > count {
                        break;
                    }
                    pending.pop_front();
                    if p.id == count {
                        // Windows sometimes reports a time before the
                        // present (composed windows): don't trust those.
                        let implausible = shown < p.submit;
                        let shown = if implausible {
                            r.stats_before_submit += 1;
                            p.submit
                        } else {
                            shown
                        };
                        // Only real on-screen times (m5-test53: 522 of 816
                        // were before the present in a window, and the
                        // refresh came out wrong).
                        if !implausible {
                            lock.landed(p.submit, shown);
                        }
                        match pres.composition() {
                            Some(m) => r.shown_how[m as usize] += 1,
                            None => r.shown_how_unknown += 1,
                        }
                        record(r, &mut sc, p, shown, &mut last_shown);
                    }
                }
                if sh.pace && !pres.variable_refresh() {
                    if let Some((period, shift)) = lock.advise(clock::now_us()) {
                        c.pace(period, shift);
                        r.pace_sent += 1;
                        r.pace_total_us += shift as i64;
                        r.pace_period_ns = period;
                    }
                }
            }
            None => {
                stats_failures += 1;
                if stats_failures > 120 && !r.exact_present {
                    // No frame statistics here: count the present call.
                    while let Some(p) = pending.pop_front() {
                        record(r, &mut sc, p, p.submit, &mut last_shown);
                    }
                }
            }
        }
    }
    Ok(())
}

unsafe fn create_window(sh: &Arc<Shared>, mon: RECT, work: RECT, fullscreen: bool) -> Res<HWND> {
    let inst: HINSTANCE = GetModuleHandleW(None)?.into();
    let arrow = LoadCursorW(None, IDC_ARROW)?;
    let class = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(wndproc),
        hInstance: inst,
        hCursor: arrow,
        lpszClassName: w!("GlassViewer"),
        ..Default::default()
    };
    RegisterClassExW(&class);
    // Windowed: 3/4 of the work area, centred.
    let (ww, wh) = (
        (work.right - work.left) * 3 / 4,
        (work.bottom - work.top) * 3 / 4,
    );
    let windowed_rect = RECT {
        left: work.left + (work.right - work.left - ww) / 2,
        top: work.top + (work.bottom - work.top - wh) / 2,
        right: work.left + (work.right - work.left - ww) / 2 + ww,
        bottom: work.top + (work.bottom - work.top - wh) / 2 + wh,
    };
    let (style, r) = if fullscreen {
        (WS_POPUP, mon)
    } else {
        (WS_OVERLAPPEDWINDOW, windowed_rect)
    };
    let title = wide(&format!(
        "Glass - {}  (Ctrl+Alt+Shift+F full screen, +R view, +Q disconnect)",
        sh.client.peer().name
    ));
    let hwnd = CreateWindowExW(
        WINDOW_EX_STYLE::default(),
        w!("GlassViewer"),
        PCWSTR(title.as_ptr()),
        style,
        r.left,
        r.top,
        r.right - r.left,
        r.bottom - r.top,
        None,
        None,
        Some(inst),
        None,
    )?;
    UI.with(|u| {
        *u.borrow_mut() = Some(Ui {
            sh: sh.clone(),
            hwnd,
            fullscreen,
            windowed_rect,
            dest: RECT::default(),
            arrow,
            host_cursor: None,
            cursor_visible: true,
            cursor_captured: false,
            relative: false,
            cursor_gen: 0,
            cursor_shape: (0, 0, 0, 0),
            rgba: Vec::with_capacity(96 * 96 * 4),
            dest_width: 0,
            ctrl: false,
            alt: false,
            shift: false,
            buttons: 0,
            render_done: false,
            notice: NOTICE_NONE,
            bar: Bar::new(hwnd).ok(),
            handle: Handle::new(hwnd, load_handle_frac()).ok(),
            stats_box: StatsBox::new(hwnd).ok(),
            stats_seen: 0,
            notice_shown: NOTICE_NONE,
            bar_seen_us: 0,
            last_bar_status_us: 0,
            // Sends what's copied now too: copy, connect, paste.
            _clip: sh.clipboard.then(|| {
                sh.client
                    .set_file_dir(Some(super::clip::file_dir(false, "viewer")));
                super::clip::ClipSync::start(sh.client.clip_link(), true)
            }),
            files_shown: String::new(),
            player: None,
            audio_floor_ms: 20.0,
            last_sync_us: 0,
            sound_sent: false,
        })
    });
    with_ui(|ui| ui.layout());
    let _ = ShowWindow(hwnd, SW_SHOW);
    to_front(hwnd);
    // Once more shortly after, in case the Glass window took the focus back.
    SetTimer(Some(hwnd), TIMER_FRONT, 300, None);
    // GLASS_SHOW_BAR=1: start with the bar shown and pinned (checks, demos).
    if std::env::var_os("GLASS_SHOW_BAR").is_some() {
        with_ui(|ui| {
            if let Some(b) = &mut ui.bar {
                b.pinned = true;
            }
            ui.show_bar();
        });
    }
    // GLASS_DEBUG_SHOT=FILE.bmp: save the top of the window (with the bar)
    // two seconds in, to check how it looks without a person watching.
    if let Some(path) = std::env::var_os("GLASS_DEBUG_SHOT") {
        SetTimer(Some(hwnd), TIMER_SHOT, 2000, None);
        DEBUG_SHOT.with(|d| *d.borrow_mut() = Some(path.into()));
    }
    SetTimer(Some(hwnd), TIMER_CURSOR, 15, None);
    Ok(hwnd)
}

/// Where the bar's handle sits across the top (0..1), kept between sessions.
fn load_handle_frac() -> f64 {
    glass_core::identity::default_dir()
        .and_then(|d| std::fs::read_to_string(d.join("bar-handle.txt")).ok())
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0.5)
}

/// The bar's Sound menu, kept between sessions: on, and the volume (%).
fn load_sound_pref() -> (bool, u32) {
    let s = glass_core::identity::default_dir()
        .and_then(|d| std::fs::read_to_string(d.join("viewer-sound.txt")).ok())
        .unwrap_or_default();
    let mut it = s.split_whitespace();
    let on = it.next() != Some("off");
    let vol = it
        .next()
        .and_then(|v| v.parse().ok())
        .filter(|v| (1..=100).contains(v))
        .unwrap_or(100);
    (on, vol)
}

fn save_sound_pref(on: bool, vol: u32) {
    if let Some(d) = glass_core::identity::default_dir() {
        let on = if on { "on" } else { "off" };
        let _ = std::fs::write(d.join("viewer-sound.txt"), format!("{on} {vol}"));
    }
}

/// The bar's Sound button.
fn sound_label(sh: &Shared) -> String {
    if !sh.sound_on.load(Ordering::Relaxed) {
        "Sound off".into()
    } else {
        match sh.volume.load(Ordering::Relaxed) {
            100 => "Sound".into(),
            v => format!("Sound \u{00B7} {v}%"),
        }
    }
}

fn save_handle_frac(f: f64) {
    if let Some(d) = glass_core::identity::default_dir() {
        let _ = std::fs::write(d.join("bar-handle.txt"), format!("{f:.3}"));
    }
}

impl Ui {
    /// The host's sound (M4b step 3): plays once it arrives; once a
    /// second, holds it so it plays just after the picture (as the Mac
    /// viewer does: sound a little late is far less noticeable than early).
    fn tick_sound(&mut self) {
        let sh = self.sh.clone();
        if !self.sound_sent {
            // Off from the last session: tell the host at once (v21).
            self.sound_sent = true;
            if !sh.sound_on.load(Ordering::Relaxed) {
                self.apply_sound();
            }
        }
        if self.player.is_none() {
            if let Some(ring) = sh.client.audio_ring() {
                let low = sh.client.trial(glass_core::protocol::TUNE_SOUND_LOW) == Some(1);
                self.player = Some(super::play::Player::start(ring, sh.gain.clone(), low));
            }
            return;
        }
        let Some(p) = &self.player else { return };
        if let Some(e) = p.problem() {
            *sh.sound_problem.lock().unwrap_or_else(|e| e.into_inner()) = Some(e);
        }
        if !p.playing.load(Ordering::Relaxed) {
            return;
        }
        let out_ms = p.output_ms.load(Ordering::Relaxed);
        sh.sound_output_ms.store(out_ms, Ordering::Relaxed);
        sh.sound_period_us
            .store(p.period_us.load(Ordering::Relaxed), Ordering::Relaxed);
        if let Some(n) = p.low_note.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            *sh.sound_low_note.lock().unwrap_or_else(|e| e.into_inner()) = Some(n);
        }
        let now = clock::now_us();
        let picture_ms = sh.picture_us.load(Ordering::Relaxed) as f64 / 1e3;
        if now < self.last_sync_us + 1_000_000 || picture_ms <= 0.0 || out_ms == 0 {
            return;
        }
        self.last_sync_us = now;
        let st = sh.client.audio_stats();
        if st.latency_ms == 0 {
            return;
        }
        let sound = st.latency_ms as f64 + out_ms as f64;
        if sh.sound_on.load(Ordering::Relaxed) {
            // For the results: how far the sound is behind the picture.
            let d = sound - picture_ms;
            let mut av = sh.av.lock().unwrap_or_else(|e| e.into_inner());
            av[0] += d;
            av[1] += 1.0;
            av[2] = av[2].min(d);
            av[3] = av[3].max(d);
            av[4] += st.queued_ms as f64;
        }
        let want = st.queued_ms as f64 + (picture_ms + 5.0 - sound);
        self.audio_floor_ms += (want.clamp(20.0, 80.0) - self.audio_floor_ms) * 0.5;
        sh.client
            .set_audio_min_target((self.audio_floor_ms * 1_000.0) as u64);
    }

    /// Puts the Sound menu's choice into effect: the volume here, and where
    /// the host sends it (v21), and keeps it for next time.
    fn apply_sound(&mut self) {
        let sh = &self.sh;
        let on = sh.sound_on.load(Ordering::Relaxed);
        let vol = sh.volume.load(Ordering::Relaxed);
        let gain = if on { vol as f32 / 100.0 } else { 0.0 };
        sh.gain.store(gain.to_bits(), Ordering::Relaxed);
        sh.client.set_sound_mode(match (on, sh.sound_on_host) {
            (true, _) => glass_core::protocol::SOUND_MODE_VIEWER,
            (false, false) => glass_core::protocol::SOUND_MODE_OFF,
            (false, true) => glass_core::protocol::SOUND_MODE_HOST,
        });
        save_sound_pref(on, vol);
        self.update_bar();
    }

    /// The bar's Sound menu: on or off, and the volume.
    fn sound_menu(&mut self) {
        const VOLUMES: [u32; 5] = [100, 75, 50, 25, 10];
        let on = self.sh.sound_on.load(Ordering::Relaxed);
        let vol = self.sh.volume.load(Ordering::Relaxed);
        let off_label = if self.sh.sound_on_host {
            "Sound off here (plays on the host)"
        } else {
            "Sound off (silent on both)"
        };
        let chosen = unsafe {
            let Ok(menu) = CreatePopupMenu() else { return };
            let add = |id: usize, label: &str, checked: bool| {
                let w: Vec<u16> = label.encode_utf16().chain(Some(0)).collect();
                let f = if checked {
                    MF_STRING | MF_CHECKED
                } else {
                    MF_STRING
                };
                let _ = AppendMenuW(menu, f, id, PCWSTR(w.as_ptr()));
            };
            add(1, "Sound on", on);
            add(2, off_label, !on);
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            for (i, v) in VOLUMES.iter().enumerate() {
                add(10 + i, &format!("Volume {v}%"), on && *v == vol);
            }
            let mut p = POINT::default();
            let _ = GetCursorPos(&mut p);
            let _ = SetForegroundWindow(self.hwnd);
            let r = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
                p.x,
                p.y,
                None,
                self.hwnd,
                None,
            );
            let _ = DestroyMenu(menu);
            r.0 as usize
        };
        match chosen {
            1 => self.sh.sound_on.store(true, Ordering::Relaxed),
            2 => self.sh.sound_on.store(false, Ordering::Relaxed),
            i @ 10..=14 => {
                self.sh.sound_on.store(true, Ordering::Relaxed);
                self.sh.volume.store(VOLUMES[i - 10], Ordering::Relaxed);
            }
            _ => return,
        }
        self.apply_sound();
    }

    /// The viewer's client area in screen coordinates.
    fn client_on_screen(&self) -> RECT {
        let mut r = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut r);
            let mut tl = POINT {
                x: r.left,
                y: r.top,
            };
            let _ = ClientToScreen(self.hwnd, &mut tl);
            RECT {
                left: tl.x,
                top: tl.y,
                right: tl.x + (r.right - r.left),
                bottom: tl.y + (r.bottom - r.top),
            }
        }
    }

    /// Puts the current view, colour and status on the bar.
    fn update_bar(&mut self) {
        let Some(bar) = &self.bar else { return };
        let c = &self.sh.client;
        let info = c.info();
        let st = c.stats();
        let status = format!(
            "{}  ·  {}x{}  ·  {}  ·  round trip {:.0} ms",
            c.peer().name,
            info.width,
            info.height,
            if info.chroma == CHROMA_444 {
                "4:4:4"
            } else {
                "4:2:0"
            },
            st.last_rtt_us as f64 / 1e3
        );
        let caps = c.host_caps();
        bar.set_state(
            info.mode,
            info.chroma == CHROMA_444,
            self.sh.can_444.load(Ordering::Relaxed) && caps & HOST_CAP_444 != 0,
            caps & HOST_CAP_VIEW_MODES != 0,
            self.fullscreen,
            self.sh.show_stats.load(Ordering::Relaxed),
            (self.sh.game_mouse.load(Ordering::Relaxed), self.relative),
            &status,
            match c.host_os() {
                HOST_OS_MAC => "Mac's screen",
                HOST_OS_WINDOWS => "PC's screen",
                _ => "Host's screen",
            },
            &sound_label(&self.sh),
        );
        self.last_bar_status_us = clock::now_us();
    }

    fn show_bar(&mut self) {
        self.update_bar();
        let r = self.client_on_screen();
        let centre = self
            .handle
            .as_ref()
            .map_or((r.left + r.right) / 2, |h| h.centre_x());
        // Below the handle, which stays (its chevron turns up to close).
        let top = self.handle.as_ref().filter(|h| h.visible).map(|h| {
            let k = unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(self.hwnd).max(96) } as i32;
            h.rect().bottom + 4 * k / 96
        });
        if let Some(bar) = &mut self.bar {
            bar.show(r, centre, top);
        }
        if let Some(h) = &self.handle {
            h.set_open(true);
        }
        self.bar_seen_us = clock::now_us();
    }

    /// Shows, moves or hides the on-screen stats, with the latest text.
    fn tick_stats(&mut self) {
        let show = self.sh.show_stats.load(Ordering::Relaxed);
        let c = self.client_on_screen();
        // Why the host isn't taking input (locked, a UAC prompt, an admin
        // window): shown even with the stats off, as on the Mac.
        let notice = self.sh.client.stats().host_notice;
        let host = self.sh.client.peer().name.clone();
        let files = files_line(&self.sh.client.clip_progress(), &host);
        let Some(b) = &mut self.stats_box else { return };
        // Files on their way: shown over the stats while they go.
        if let Some(line) = files.filter(|_| notice == NOTICE_NONE) {
            if line != self.files_shown {
                b.set_text(&line);
                self.files_shown = line;
            }
            b.place(c);
            return;
        }
        if !self.files_shown.is_empty() {
            self.files_shown.clear();
            self.notice_shown = NOTICE_NONE;
            self.stats_seen = self.stats_seen.wrapping_sub(1);
            if !show && notice == NOTICE_NONE {
                b.hide();
                return;
            }
        }
        if !show {
            if notice == NOTICE_NONE {
                self.notice_shown = NOTICE_NONE;
                b.hide();
                return;
            }
            if notice != self.notice_shown {
                self.notice_shown = notice;
                b.set_text(&notice_text(notice, &host));
            }
            b.place(c);
            return;
        }
        if self.notice_shown != NOTICE_NONE {
            // Back to the stats text on the next update.
            self.notice_shown = NOTICE_NONE;
            self.stats_seen = self.stats_seen.wrapping_sub(1);
        }
        let g = self.sh.stats_gen.load(Ordering::Relaxed);
        if g != self.stats_seen {
            self.stats_seen = g;
            let t = self
                .sh
                .stats_text
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            b.set_text(&t);
        }
        b.place(c);
    }

    fn hide_bar(&mut self) {
        if let Some(b) = &mut self.bar {
            b.hide();
        }
        if let Some(h) = &self.handle {
            h.set_open(false);
        }
    }

    /// Hides the bar once the pointer has left it for a moment (unless pinned).
    fn tick_bar(&mut self) {
        let now = clock::now_us();
        let (visible, pinned, r) = match &self.bar {
            Some(b) => (b.visible, b.pinned, b.rect()),
            None => return,
        };
        if !visible {
            // The handle follows the window (moves, resizes, full screen).
            let c = self.client_on_screen();
            if let Some(h) = &mut self.handle {
                h.place(c);
            }
            return;
        }
        if now.saturating_sub(self.last_bar_status_us) > 500_000 {
            self.update_bar();
        }
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }
        let over = |r: RECT| {
            pt.x >= r.left - 12 && pt.x < r.right + 12 && pt.y >= r.top - 12 && pt.y < r.bottom + 12
        };
        // The handle above it counts as the bar.
        let near = over(r)
            || self
                .handle
                .as_ref()
                .is_some_and(|h| h.visible && over(h.rect()));
        if near || pinned {
            self.bar_seen_us = now;
        } else if now.saturating_sub(self.bar_seen_us) > 700_000 {
            self.hide_bar();
        }
    }

    /// A click on the bar.
    /// The bar's Keys menu: the shortcuts Windows keeps for itself, sent to
    /// the host on a click (no keyboard hook needed).
    /// The Rate menu (v19): this screen's refresh, half or a third: even
    /// fractions, so each frame is on screen for whole refreshes (a rate in
    /// between would judder on a fixed-refresh screen).
    fn rate_menu(&mut self) {
        let hz = self.sh.screen_hz.max(30);
        let mut rates: Vec<u32> = vec![hz];
        for d in [2, 3] {
            let r = hz / d;
            if r >= 20 && !rates.contains(&r) {
                rates.push(r);
            }
        }
        let now = self.sh.frame_cap.load(Ordering::Relaxed);
        let chosen = unsafe {
            let Ok(menu) = CreatePopupMenu() else { return };
            for (i, &r) in rates.iter().enumerate() {
                let label = if i == 0 {
                    format!("{r} Hz (this screen)")
                } else {
                    format!("{r} Hz (1/{} of it)", hz / r)
                };
                let on = if i == 0 { now == 0 } else { now == r };
                let w: Vec<u16> = label.encode_utf16().chain(Some(0)).collect();
                let flags = if on {
                    MF_STRING | MF_CHECKED
                } else {
                    MF_STRING
                };
                let _ = AppendMenuW(menu, flags, i + 1, PCWSTR(w.as_ptr()));
            }
            let mut p = POINT::default();
            let _ = GetCursorPos(&mut p);
            let _ = SetForegroundWindow(self.hwnd);
            let r = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
                p.x,
                p.y,
                None,
                self.hwnd,
                None,
            );
            let _ = DestroyMenu(menu);
            r.0 as usize
        };
        if let Some(i) = chosen.checked_sub(1).filter(|&i| i < rates.len()) {
            let cap = if i == 0 { 0 } else { rates[i] };
            self.sh.frame_cap.store(cap, Ordering::Relaxed);
            self.sh.client.set_frame_cap(cap as u16);
            println!(
                "Rate: {}",
                if cap == 0 {
                    format!("{hz} Hz (this screen)")
                } else {
                    format!("{cap} Hz")
                }
            );
        }
    }

    fn keys_menu(&mut self) {
        // HID usages: Ctrl, Shift, Alt, GUI (Win / Cmd), and keys.
        const CTRL: u8 = 0xE0;
        const SHIFT: u8 = 0xE1;
        const ALT: u8 = 0xE2;
        const GUI: u8 = 0xE3;
        const TAB: u8 = 0x2B;
        const ESC: u8 = 0x29;
        const SPACE: u8 = 0x2C;
        const UP: u8 = 0x52;
        let mac = self.sh.client.host_os() == HOST_OS_MAC;
        let items: &[(&str, &[u8])] = if mac {
            &[
                ("Spotlight  (\u{2318}Space)", &[GUI, SPACE]),
                ("Switch apps  (\u{2318}Tab)", &[GUI, TAB]),
                ("Mission Control  (\u{2303}\u{2191})", &[CTRL, UP]),
                ("Screenshot  (\u{2318}\u{21E7}4)", &[GUI, SHIFT, 0x21]),
                ("Force Quit  (\u{2318}\u{2325}Esc)", &[GUI, ALT, ESC]),
            ]
        } else {
            &[
                ("Start  (Win)", &[GUI]),
                ("Switch apps  (Alt+Tab)", &[ALT, TAB]),
                ("Show desktop  (Win+D)", &[GUI, 0x07]),
                ("File Explorer  (Win+E)", &[GUI, 0x08]),
                ("Screenshot  (Win+Shift+S)", &[GUI, SHIFT, 0x16]),
                // The Glass service on the PC asks Windows for it (sas.rs).
                (
                    "Ctrl+Alt+Del  (needs the Glass service)",
                    &[CTRL, ALT, 0x4C],
                ),
            ]
        };
        let chosen = unsafe {
            let Ok(menu) = CreatePopupMenu() else { return };
            for (i, (label, _)) in items.iter().enumerate() {
                let w: Vec<u16> = label.encode_utf16().chain(Some(0)).collect();
                let _ = AppendMenuW(menu, MF_STRING, i + 1, PCWSTR(w.as_ptr()));
            }
            let mut p = POINT::default();
            let _ = GetCursorPos(&mut p);
            let _ = SetForegroundWindow(self.hwnd);
            let r = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
                p.x,
                p.y,
                None,
                self.hwnd,
                None,
            );
            let _ = DestroyMenu(menu);
            r.0 as usize
        };
        if let Some((label, keys)) = chosen.checked_sub(1).and_then(|i| items.get(i)) {
            let c = &self.sh.client;
            c.input_release_all();
            for &k in keys.iter() {
                c.input_key(k, true);
            }
            for &k in keys.iter().rev() {
                c.input_key(k, false);
            }
            self.sh.keys_sent.fetch_add(1, Ordering::Relaxed);
            println!("Keys menu: {label}");
        }
    }

    fn bar_command(&mut self, id: usize) {
        let sh = self.sh.clone();
        let c = &sh.client;
        match id {
            i if (bar::ID_VIEW..bar::ID_VIEW + MODE_COUNT as usize).contains(&i) => {
                let m = (i - bar::ID_VIEW) as u8;
                sh.mode.store(m, Ordering::Relaxed);
                println!("Asking the host for: {} ...", mode_name(m));
                c.set_mode(m, sh.allow_444());
            }
            bar::ID_420 | bar::ID_444 => {
                let want = id == bar::ID_444;
                sh.want_444.store(want, Ordering::Relaxed);
                println!(
                    "Asking the host for {} ...",
                    if want { "full colour (4:4:4)" } else { "4:2:0" }
                );
                c.set_mode(sh.mode.load(Ordering::Relaxed), sh.allow_444());
            }
            bar::ID_FULLSCREEN => {
                self.toggle_fullscreen();
                if self.bar.as_ref().is_some_and(|b| b.visible) {
                    self.show_bar();
                }
            }
            bar::ID_HANDLE => {
                if self.bar.as_ref().is_some_and(|b| b.visible) {
                    self.hide_bar();
                } else {
                    self.show_bar();
                }
            }
            bar::ID_HANDLE_MOVED => {
                let c = self.client_on_screen();
                if let Some(h) = &mut self.handle {
                    h.moved(c);
                    save_handle_frac(h.frac);
                }
            }
            bar::ID_STATS => {
                let on = !self.sh.show_stats.load(Ordering::Relaxed);
                self.sh.show_stats.store(on, Ordering::Relaxed);
                self.tick_stats();
            }
            bar::ID_GAME_MOUSE => {
                let on = !self.sh.game_mouse.load(Ordering::Relaxed);
                self.sh.game_mouse.store(on, Ordering::Relaxed);
                println!(
                    "Game mouse {} for this session.",
                    if on { "allowed" } else { "off" }
                );
                self.update_relative();
                self.update_bar();
            }
            bar::ID_KEYS => self.keys_menu(),
            bar::ID_RATE => self.rate_menu(),
            bar::ID_SOUND => self.sound_menu(),
            bar::ID_PIN => {
                if let Some(b) = &mut self.bar {
                    b.pinned = !b.pinned;
                }
            }
            bar::ID_DISCONNECT => unsafe {
                let _ = PostMessageW(Some(self.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            },
            _ => {}
        }
        self.update_bar();
    }

    /// Recomputes the picture area after a size change.
    fn layout(&mut self) {
        let (w, h) = client_size(self.hwnd);
        self.sh
            .size
            .store((w as u64) << 32 | h as u64, Ordering::Relaxed);
        let info = self.sh.client.info();
        self.dest = fit((w, h), (info.width as u32, info.height as u32));
        if self.dest.right - self.dest.left != self.dest_width {
            self.dest_width = self.dest.right - self.dest.left;
            self.cursor_gen = self.cursor_gen.wrapping_sub(1); // rescale the pointer
        }
    }

    /// Client point -> normalised picture position (clamped to the picture).
    fn to_host(&self, x: i32, y: i32) -> (u16, u16) {
        let d = self.dest;
        let (w, h) = ((d.right - d.left).max(2), (d.bottom - d.top).max(2));
        let nx = ((x - d.left).clamp(0, w - 1) as i64 * 65535 / (w - 1) as i64) as u16;
        let ny = ((y - d.top).clamp(0, h - 1) as i64 * 65535 / (h - 1) as i64) as u16;
        (nx, ny)
    }

    fn in_picture(&self, x: i32, y: i32) -> bool {
        let d = self.dest;
        x >= d.left && x < d.right && y >= d.top && y < d.bottom
    }

    fn toggle_fullscreen(&mut self) {
        unsafe {
            if self.fullscreen {
                let r = self.windowed_rect;
                SetWindowLongPtrW(
                    self.hwnd,
                    GWL_STYLE,
                    (WS_OVERLAPPEDWINDOW | WS_VISIBLE).0 as isize,
                );
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOP),
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_FRAMECHANGED,
                );
            } else {
                let _ = GetWindowRect(self.hwnd, &mut self.windowed_rect);
                let mon = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
                let mut info = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                let _ = GetMonitorInfoW(mon, &mut info);
                let r = info.rcMonitor;
                SetWindowLongPtrW(self.hwnd, GWL_STYLE, (WS_POPUP | WS_VISIBLE).0 as isize);
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOP),
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_FRAMECHANGED,
                );
            }
        }
        self.fullscreen = !self.fullscreen;
        self.layout();
    }

    /// Polls the host's pointer and rebuilds our cursor when it changes.
    fn poll_cursor(&mut self) {
        let info = self.sh.client.cursor(self.cursor_gen, &mut self.rgba);
        self.update_relative();
        if info.generation == self.cursor_gen {
            return;
        }
        self.cursor_gen = info.generation;
        self.cursor_visible = info.visible;
        self.cursor_captured = info.captured;
        self.update_relative();
        let shape = (info.width, info.height, info.hot_x, info.hot_y);
        let n = info.width as usize * info.height as usize * 4;
        if n > 0 && self.rgba.len() >= n {
            let scale = self.dest_width.max(1) as f64 / self.sh.client.info().width.max(1) as f64;
            if let Some(c) = unsafe { make_cursor(&self.rgba[..n], shape, scale) } {
                if let Some(old) = self.host_cursor.replace(c) {
                    unsafe {
                        let _ = DestroyCursor(old);
                    }
                }
            }
            self.cursor_shape = shape;
        }
        self.apply_cursor();
    }

    /// Game mouse on while wanted, a game on the host holds its pointer and
    /// this window is in front; off otherwise. Cheap: called every tick.
    fn update_relative(&mut self) {
        let want = self.sh.game_mouse.load(Ordering::Relaxed)
            && self.cursor_captured
            && unsafe { GetForegroundWindow() } == self.hwnd;
        if want == self.relative {
            if want {
                self.confine(); // the window may have moved or resized
            }
            return;
        }
        self.relative = want;
        self.sh.client.input_relative(want);
        let dev = RAWINPUTDEVICE {
            usUsagePage: 1, // generic desktop
            usUsage: 2,     // mouse
            dwFlags: if want {
                RAWINPUTDEVICE_FLAGS(0)
            } else {
                RIDEV_REMOVE
            },
            hwndTarget: if want { self.hwnd } else { HWND::default() },
        };
        unsafe {
            let _ = RegisterRawInputDevices(&[dev], std::mem::size_of::<RAWINPUTDEVICE>() as u32);
            if want {
                self.confine();
            } else {
                let _ = ClipCursor(None);
            }
        }
        println!(
            "Game mouse {}.",
            if want {
                "on: a game on the host has the pointer"
            } else {
                "off"
            }
        );
    }

    /// Keeps this PC's pointer inside the picture while game mouse is on.
    fn confine(&self) {
        let d = self.dest;
        let (mut a, mut b) = (
            POINT {
                x: d.left,
                y: d.top,
            },
            POINT {
                x: d.right,
                y: d.bottom,
            },
        );
        unsafe {
            let _ = ClientToScreen(self.hwnd, &mut a);
            let _ = ClientToScreen(self.hwnd, &mut b);
            let _ = ClipCursor(Some(&RECT {
                left: a.x,
                top: a.y,
                right: b.x,
                bottom: b.y,
            }));
        }
    }

    /// One raw mouse report (game mouse): its movement to the host.
    fn raw_input(&self, lparam: LPARAM) {
        let mut ri = RAWINPUT::default();
        let mut size = std::mem::size_of::<RAWINPUT>() as u32;
        let n = unsafe {
            GetRawInputData(
                HRAWINPUT(lparam.0 as _),
                RID_INPUT,
                Some(&mut ri as *mut _ as *mut _),
                &mut size,
                std::mem::size_of::<RAWINPUTHEADER>() as u32,
            )
        };
        if n == u32::MAX || ri.header.dwType != RIM_TYPEMOUSE.0 {
            return;
        }
        let m = unsafe { ri.data.mouse };
        // Injected movement (no device; a Glass host on this PC) isn't the
        // user's, and absolute reports (tablets, remote tools) aren't deltas.
        if ri.header.hDevice.is_invalid()
            || m.ulExtraInformation as usize == super::inject::GLASS_MARK
            || m.usFlags.0 & MOUSE_MOVE_ABSOLUTE.0 != 0
        {
            return;
        }
        if m.lLastX != 0 || m.lLastY != 0 {
            self.sh.client.input_move_by(m.lLastX, m.lLastY);
        }
    }

    /// Sets the cursor now if the pointer is over the picture.
    fn apply_cursor(&self) {
        unsafe {
            let mut pt = POINT::default();
            if GetCursorPos(&mut pt).is_err() || GetForegroundWindow() != self.hwnd {
                return;
            }
            let _ = ScreenToClient(self.hwnd, &mut pt);
            if self.in_picture(pt.x, pt.y) {
                SetCursor(self.picture_cursor());
            }
        }
    }

    fn picture_cursor(&self) -> Option<HCURSOR> {
        if !self.cursor_visible {
            None
        } else {
            Some(self.host_cursor.unwrap_or(self.arrow))
        }
    }

    fn button(&mut self, b: u8, down: bool, lparam: LPARAM) {
        // A click on the picture brings the viewer to the front, so keys
        // follow (m3f-test3: keys went to another window after clicking).
        if down {
            unsafe {
                if GetForegroundWindow() != self.hwnd {
                    let _ = SetForegroundWindow(self.hwnd);
                }
                let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(Some(self.hwnd));
            }
        }
        let (x, y) = xy(lparam);
        let (nx, ny) = self.to_host(x, y);
        self.sh.client.input_button(b, down, nx, ny);
        let bit = 1u8 << b;
        unsafe {
            if down {
                if self.buttons == 0 {
                    SetCapture(self.hwnd);
                }
                self.buttons |= bit;
            } else {
                self.buttons &= !bit;
                if self.buttons == 0 {
                    let _ = ReleaseCapture();
                }
            }
        }
    }
}

fn xy(lparam: LPARAM) -> (i32, i32) {
    let v = lparam.0 as u32;
    ((v & 0xFFFF) as i16 as i32, (v >> 16) as i16 as i32)
}

/// Straight-alpha RGBA -> a Windows cursor, scaled like the picture.
unsafe fn make_cursor(
    rgba: &[u8],
    (w, h, hx, hy): (u16, u16, u16, u16),
    scale: f64,
) -> Option<HCURSOR> {
    let (w, h) = (w as usize, h as usize);
    let tw = ((w as f64 * scale).round() as usize).clamp(1, 256);
    let th = ((h as f64 * scale).round() as usize).clamp(1, 256);
    let mut hdr = BITMAPV5HEADER {
        bV5Size: std::mem::size_of::<BITMAPV5HEADER>() as u32,
        bV5Width: tw as i32,
        bV5Height: -(th as i32), // top-down
        bV5Planes: 1,
        bV5BitCount: 32,
        bV5Compression: BI_BITFIELDS,
        bV5RedMask: 0x00FF_0000,
        bV5GreenMask: 0x0000_FF00,
        bV5BlueMask: 0x0000_00FF,
        bV5AlphaMask: 0xFF00_0000,
        ..Default::default()
    };
    let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
    let color = CreateDIBSection(
        None,
        &mut hdr as *mut BITMAPV5HEADER as *const BITMAPINFO,
        DIB_RGB_COLORS,
        &mut bits,
        None,
        0,
    )
    .ok()?;
    if bits.is_null() {
        let _ = DeleteObject(HGDIOBJ(color.0));
        return None;
    }
    let dst = std::slice::from_raw_parts_mut(bits as *mut u8, tw * th * 4);
    for y in 0..th {
        let sy = (y * h / th).min(h - 1);
        for x in 0..tw {
            let sx = (x * w / tw).min(w - 1);
            let s = (sy * w + sx) * 4;
            let d = (y * tw + x) * 4;
            dst[d] = rgba[s + 2];
            dst[d + 1] = rgba[s + 1];
            dst[d + 2] = rgba[s];
            dst[d + 3] = rgba[s + 3];
        }
    }
    let mask = CreateBitmap(tw as i32, th as i32, 1, 1, None);
    let ii = ICONINFO {
        fIcon: false.into(),
        xHotspot: ((hx as f64 * scale).round() as u32).min(tw as u32 - 1),
        yHotspot: ((hy as f64 * scale).round() as u32).min(th as u32 - 1),
        hbmMask: mask,
        hbmColor: color,
    };
    let icon = CreateIconIndirect(&ii);
    let _ = DeleteObject(HGDIOBJ(color.0));
    let _ = DeleteObject(HGDIOBJ(mask.0));
    icon.ok().map(|i| HCURSOR(i.0))
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let handled = with_ui(|ui| -> Option<LRESULT> {
        let sh = ui.sh.clone();
        let c = &sh.client;
        match msg {
            WM_INPUT => {
                if ui.relative {
                    ui.raw_input(lparam);
                }
                None // DefWindowProc frees the report
            }
            WM_MOUSEMOVE => {
                let (x, y) = xy(lparam);
                let (nx, ny) = ui.to_host(x, y);
                c.input_move(nx, ny);
                Some(LRESULT(0))
            }
            bar::WM_BAR_COMMAND => {
                ui.bar_command(wparam.0);
                Some(LRESULT(0))
            }
            // Typing: when the keyboard hook takes a key it never gets here;
            // when Windows has dropped the hook (m3f-test5: 0 presses seen
            // by it) the focused viewer still gets every key as a message.
            // Keys a Glass host on this PC typed into this window (a test on
            // one PC) aren't the user's: sending them back loops for ever.
            WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP
                if windows::Win32::UI::WindowsAndMessaging::GetMessageExtraInfo().0 as usize
                    == super::inject::GLASS_MARK =>
            {
                Some(LRESULT(0))
            }
            WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP => {
                let down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
                let vk = wparam.0 as u16;
                let held = |k: VIRTUAL_KEY| GetKeyState(k.0 as i32) < 0;
                if down && held(VK_CONTROL) && held(VK_MENU) && held(VK_SHIFT) {
                    let chord = if vk == VK_F.0 {
                        Some(WM_TOGGLE_FULLSCREEN)
                    } else if vk == VK_C.0 {
                        Some(WM_TOGGLE_444)
                    } else if vk == VK_R.0 {
                        Some(WM_NEXT_MODE)
                    } else if vk == VK_Q.0 || vk == VK_W.0 {
                        Some(WM_CLOSE)
                    } else {
                        None
                    };
                    if let Some(m) = chord {
                        c.input_release_all();
                        let _ = PostMessageW(Some(hwnd), m, WPARAM(0), LPARAM(0));
                        return Some(LRESULT(0));
                    }
                    if vk == VK_M.0 {
                        let _ = PostMessageW(
                            Some(hwnd),
                            bar::WM_BAR_COMMAND,
                            WPARAM(bar::ID_GAME_MOUSE),
                            LPARAM(0),
                        );
                        return Some(LRESULT(0));
                    }
                    if vk == VK_S.0 {
                        let _ = PostMessageW(
                            Some(hwnd),
                            bar::WM_BAR_COMMAND,
                            WPARAM(bar::ID_STATS),
                            LPARAM(0),
                        );
                        return Some(LRESULT(0));
                    }
                }
                let scan = ((lparam.0 >> 16) & 0xFF) as u16;
                let ext = (lparam.0 >> 24) & 1 == 1;
                let hid = win_scan_to_hid(scan, ext);
                if hid != 0 {
                    c.input_key(pc_key_for_mac(hid, sh.rule), down);
                    if down {
                        KEYS_WINDOW.fetch_add(1, Ordering::Relaxed);
                        sh.keys_sent.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONDOWN | WM_LBUTTONUP => {
                ui.button(BUTTON_LEFT, msg == WM_LBUTTONDOWN, lparam);
                Some(LRESULT(0))
            }
            WM_RBUTTONDOWN | WM_RBUTTONUP => {
                ui.button(BUTTON_RIGHT, msg == WM_RBUTTONDOWN, lparam);
                Some(LRESULT(0))
            }
            WM_MBUTTONDOWN | WM_MBUTTONUP => {
                ui.button(BUTTON_MIDDLE, msg == WM_MBUTTONDOWN, lparam);
                Some(LRESULT(0))
            }
            WM_XBUTTONDOWN | WM_XBUTTONUP => {
                let b = if (wparam.0 >> 16) as u16 == XBUTTON1 {
                    BUTTON_BACK
                } else {
                    BUTTON_FORWARD
                };
                ui.button(b, msg == WM_XBUTTONDOWN, lparam);
                Some(LRESULT(1))
            }
            WM_MOUSEWHEEL => {
                c.input_scroll((wparam.0 >> 16) as u16 as i16, 0);
                Some(LRESULT(0))
            }
            WM_MOUSEHWHEEL => {
                c.input_scroll(0, (wparam.0 >> 16) as u16 as i16);
                Some(LRESULT(0))
            }
            WM_SETCURSOR if (lparam.0 & 0xFFFF) as u32 == HTCLIENT => {
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                let _ = ScreenToClient(hwnd, &mut pt);
                let cur = if ui.in_picture(pt.x, pt.y) {
                    ui.picture_cursor()
                } else {
                    Some(ui.arrow)
                };
                SetCursor(cur);
                Some(LRESULT(1))
            }
            WM_TIMER if wparam.0 == TIMER_FRONT => {
                let _ = KillTimer(Some(hwnd), TIMER_FRONT);
                to_front(hwnd);
                Some(LRESULT(0))
            }
            WM_ACTIVATEAPP => {
                // Glass came to the front, or left it: the keyboard hook
                // only while it's in front.
                if wparam.0 != 0 {
                    if ui.sh.hook {
                        install_hook();
                    }
                } else {
                    remove_hook();
                }
                None
            }
            WM_TIMER if wparam.0 == TIMER_SHOT => {
                let _ = KillTimer(Some(hwnd), TIMER_SHOT);
                if let Some(p) = DEBUG_SHOT.with(|d| d.borrow_mut().take()) {
                    save_shot(hwnd, &p);
                }
                Some(LRESULT(0))
            }
            WM_TIMER if wparam.0 == TIMER_CURSOR => {
                ui.tick_sound();
                ui.poll_cursor();
                ui.tick_bar();
                ui.tick_stats();
                let notice = c.stats().host_notice;
                if notice != ui.notice {
                    ui.notice = notice;
                    match notice {
                        NOTICE_NONE => println!("Input works again."),
                        _ => println!(
                            "The host can't take input right now (notice {notice}); see the host's window."
                        ),
                    }
                }
                Some(LRESULT(0))
            }
            WM_SIZE => {
                ui.layout();
                Some(LRESULT(0))
            }
            WM_TOGGLE_FULLSCREEN => {
                ui.toggle_fullscreen();
                Some(LRESULT(0))
            }
            WM_STREAM_CHANGED => {
                ui.layout();
                ui.update_bar();
                let i = c.info();
                println!(
                    "Now showing: {} at {}x{}, {}.",
                    mode_name(i.mode),
                    i.width,
                    i.height,
                    if i.chroma == CHROMA_444 {
                        "full colour 4:4:4"
                    } else {
                        "4:2:0"
                    }
                );
                Some(LRESULT(0))
            }
            WM_NEXT_MODE if c.host_caps() & HOST_CAP_VIEW_MODES == 0 => {
                println!("This host can only show its own screen (other views need a virtual display there).");
                Some(LRESULT(0))
            }
            WM_NEXT_MODE => {
                let next = (sh.mode.load(Ordering::Relaxed) + 1) % MODE_COUNT;
                sh.mode.store(next, Ordering::Relaxed);
                println!("Asking the host for: {} ...", mode_name(next));
                c.set_mode(next, sh.allow_444());
                Some(LRESULT(0))
            }
            WM_TOGGLE_444 => {
                let want = !sh.want_444.load(Ordering::Relaxed);
                sh.want_444.store(want, Ordering::Relaxed);
                if want && !sh.can_444.load(Ordering::Relaxed) {
                    println!("Full colour (4:4:4) isn't available on this PC; staying on 4:2:0.");
                } else {
                    println!("Asking the host for {} ...", if want { "full colour (4:4:4)" } else { "4:2:0" });
                }
                c.set_mode(sh.mode.load(Ordering::Relaxed), sh.allow_444());
                Some(LRESULT(0))
            }
            WM_ACTIVATE if (wparam.0 & 0xFFFF) as u32 == WA_INACTIVE => {
                // Let go of everything so nothing stays held on the host.
                c.input_release_all();
                ui.update_relative();
                ui.ctrl = false;
                ui.alt = false;
                ui.shift = false;
                ui.buttons = 0;
                None
            }
            WM_CLOSE => {
                ui.sh.end("viewer closed");
                if ui.render_done {
                    let _ = DestroyWindow(hwnd);
                }
                Some(LRESULT(0))
            }
            WM_RENDER_DONE => {
                ui.render_done = true;
                None // destroy below, outside the borrow
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                Some(LRESULT(0))
            }
            _ => None,
        }
    })
    .flatten();
    if msg == WM_RENDER_DONE {
        let _ = DestroyWindow(hwnd);
        return LRESULT(0);
    }
    if msg == WM_DESTROY && handled.is_none() {
        PostQuitMessage(0);
    }
    handled.unwrap_or_else(|| DefWindowProcW(hwnd, msg, wparam, lparam))
}

/// Sends keys to the host while the viewer window is in front, so Windows
/// shortcuts (Win, Alt+Tab, Alt+F4) go there too. Ctrl+Alt+Del can't be
/// caught; it stays with this PC.
unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        let down = matches!(wparam.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
        // GLASS_DEBUG_INJECTED_KEYS=1: take scripted keys too (local checks).
        static TAKE_INJECTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let take =
            *TAKE_INJECTED.get_or_init(|| std::env::var_os("GLASS_DEBUG_INJECTED_KEYS").is_some());
        let ours = kb.dwExtraInfo == super::inject::GLASS_MARK;
        let injected = kb.flags.0 & LLKHF_INJECTED.0 != 0 && (!take || ours);
        if down && !injected {
            KEYS_SEEN.fetch_add(1, Ordering::Relaxed);
        }
        let handled = if injected {
            Some(false)
        } else {
            with_ui(|ui| {
                // Ours if the viewer or one of its own pop-ups (bar, handle,
                // stats) is in front.
                let front = GetForegroundWindow();
                let mine = front == ui.hwnd || GetAncestor(front, GA_ROOTOWNER) == ui.hwnd;
                if !mine {
                    if down {
                        KEYS_NOT_FRONT.fetch_add(1, Ordering::Relaxed);
                        if let Ok(mut w) = KEYS_WENT_TO.try_lock() {
                            if w.is_empty() {
                                *w = describe_window(front);
                            }
                        }
                    }
                    return false;
                }
                let vk = kb.vkCode as u16;
                match vk {
                    0x10 | 0xA0 | 0xA1 => ui.shift = down,
                    0x11 | 0xA2 | 0xA3 => ui.ctrl = down,
                    0x12 | 0xA4 | 0xA5 => ui.alt = down,
                    _ => {}
                }
                if down && ui.ctrl && ui.alt && ui.shift {
                    let msg = if vk == VK_F.0 {
                        Some(WM_TOGGLE_FULLSCREEN)
                    } else if vk == VK_C.0 {
                        Some(WM_TOGGLE_444)
                    } else if vk == VK_S.0 {
                        let _ = PostMessageW(
                            Some(ui.hwnd),
                            bar::WM_BAR_COMMAND,
                            WPARAM(bar::ID_STATS),
                            LPARAM(0),
                        );
                        return true;
                    } else if vk == VK_R.0 {
                        Some(WM_NEXT_MODE)
                    } else if vk == VK_Q.0 || vk == VK_W.0 {
                        Some(WM_CLOSE)
                    } else {
                        None
                    };
                    if let Some(msg) = msg {
                        ui.sh.client.input_release_all();
                        let _ = PostMessageW(Some(ui.hwnd), msg, WPARAM(0), LPARAM(0));
                        return true;
                    }
                }
                let ext = kb.flags.0 & LLKHF_EXTENDED.0 != 0;
                let hid = win_scan_to_hid(kb.scanCode as u16, ext);
                if hid != 0 {
                    ui.sh
                        .client
                        .input_key(pc_key_for_mac(hid, ui.sh.rule), down);
                    if down {
                        ui.sh.keys_sent.fetch_add(1, Ordering::Relaxed);
                    }
                }
                true
            })
        };
        if handled.is_none() && down && !injected {
            KEYS_BUSY.fetch_add(1, Ordering::Relaxed);
        }
        let eaten = handled.unwrap_or(false);
        if eaten {
            return LRESULT(1);
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}
