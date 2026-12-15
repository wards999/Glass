//! The Glass window on Windows (M3d): `Glass.exe`, drawn with egui.
//!
//! Glass is an enabler: this window exists to get you into a remote screen
//! fast, so it is one calm column. Devices on the network are big rows (click
//! one to connect); sharing this PC is a switch in a card at the bottom, with
//! the pairing code shown in large tiles when another device asks. Settings
//! (theme, start view, colour, paired devices) sit behind the gear; light and
//! dark follow Windows unless chosen. Closing while sharing keeps Glass in the
//! tray. The command line (`glass-cli`) stays for tests and CI.
//!
//! Threads: egui's on the main thread; connecting, pairing and each viewer
//! session on workers (the viewer opens its own window); sharing runs
//! `host_with` on its own thread. Workers report back on a channel and wake
//! the UI with `request_repaint`.
//!
//! Checks: GLASS_DEBUG_SHOT=FILE.bmp saves the window after 3 s and quits;
//! GLASS_DEBUG_DEMO=1 (or =share, =settings) shows sample devices (and a pairing code).

use super::{browse, viewer, Res};
use eframe::egui::{
    self, pos2, vec2, Align, Align2, Color32, CornerRadius, CursorIcon, FontFamily, FontId, Layout,
    Margin, Rect, RichText, Sense, Stroke, StrokeKind, ThemePreference,
};
use glass_core::identity::{
    fingerprint_hex, fingerprint_short, Device, Peer, ROLE_HOST, ROLE_VIEWER,
};
use glass_core::net::{pair_begin, Client, ConnectError, HostEvent, Pairing};
use glass_core::protocol::{
    DEFAULT_PORT, MODE_FIT, MODE_FIT_LARGER, MODE_FIT_MORE_SPACE, MODE_HOST_SCREEN,
    PROTOCOL_VERSION,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// From workers (and the tray) to the UI.
enum Msg {
    AskPin(Pairing, String, u16),
    Failed(String),
    Report(String),
    Status(String),
    Host(HostEvent),
    HostLine(String),
    HostStopped(String),
    TrayOpen,
    /// The connection dropped; the viewer is trying again.
    Reconnecting,
    TrayShare,
    TrayQuit,
    /// Quit whatever the service does (the debug shot).
    Exit,
    /// "Check for updates" in the tray (ADR 0044).
    TrayCheckUpdates,
    /// Updates (ADR 0044): what the check or the update is doing now.
    Update(Upd),
    /// The new build is installed: start it and quit.
    UpdateReady(std::path::PathBuf),
}

/// Updates on request (ADR 0044): the Settings section's state.
#[derive(Clone)]
enum Upd {
    Idle,
    Busy(String),
    Newer(glass_core::update::Pick),
    Newest,
    Failed(String),
}

/// Where workers send, and how they wake the UI.
#[derive(Clone)]
struct Wake {
    tx: Sender<Msg>,
    ctx: egui::Context,
}

impl Wake {
    fn send(&self, m: Msg) {
        let _ = self.tx.send(m);
        self.ctx.request_repaint();
    }
}

/// Wakes the window when what it shows changed: the devices on the
/// network, the service, its status, the virtual display (checked every
/// 1.5 s off the UI thread), and once every 30 s anyway (m5-test146).
fn watch_for_changes(ctx: egui::Context) {
    let _ = std::thread::Builder::new()
        .name("glass-watch".into())
        .spawn(move || {
            let mut last = None;
            let mut painted = Instant::now();
            let mut looking = true;
            loop {
                std::thread::sleep(Duration::from_millis(1500));
                let shown = SHOWN.load(Ordering::Relaxed);
                if !shown {
                    if looking {
                        browse::stop();
                        looking = false;
                    }
                    continue;
                }
                if !looking {
                    let _ = browse::start();
                    looking = true;
                    last = None;
                }
                let svc = super::service::state();
                // Who is on the network, not when each last announced itself
                // (`seen`): every announcement repainted (m5-test146, QUIETPC:
                // the window still 22 times in 100 s).
                let devices: Vec<_> = browse::list()
                    .into_iter()
                    .map(|f| (f.name, f.address, f.port, f.fp, f.os, f.version))
                    .collect();
                let now = (
                    devices,
                    svc,
                    super::service::sharing_off(),
                    super::service::installed_build(),
                    super::vdisplay::installed(),
                    (svc == super::service::State::Running)
                        .then(super::service::Status::read)
                        .flatten(),
                );
                if last.as_ref() != Some(&now) || painted.elapsed() >= Duration::from_secs(30) {
                    ctx.request_repaint();
                    painted = Instant::now();
                }
                last = Some(now);
            }
        });
}

static TRAY_WAKE: OnceLock<Mutex<Option<Wake>>> = OnceLock::new();

/// Asks a running Glass to open its window (`first_instance`).
const OPEN_EVENT: windows::core::PCWSTR = windows::core::w!("Local\\GlassOpenWindow");

/// One Glass at a time (m5-test154; sign-in now starts one in the tray).
/// If one is already running: asks it to open its window (unless this one
/// is the sign-in start) and returns false. `restarted`: the old window is
/// on its way out ("Restart as administrator"), so wait up to 10 s for it.
pub fn first_instance(tray: bool, restarted: bool) -> bool {
    use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows::Win32::System::Threading::{CreateEventW, SetEvent};
    let deadline = Instant::now() + Duration::from_secs(if restarted { 10 } else { 0 });
    loop {
        let h = unsafe { CreateEventW(None, false, false, OPEN_EVENT) };
        let exists = match &h {
            Ok(_) => (unsafe { GetLastError() }) == ERROR_ALREADY_EXISTS,
            // Another user's or an elevated Glass's: there is one.
            Err(_) => true,
        };
        if !exists {
            // Kept for the process's life: it marks this one as running.
            if let Ok(h) = h {
                let _ = OPEN_HANDLE.set(h.0 as usize);
            }
            return true;
        }
        if Instant::now() >= deadline {
            if let Ok(h) = h {
                if !tray {
                    let _ = unsafe { SetEvent(h) };
                }
                let _ = unsafe { windows::Win32::Foundation::CloseHandle(h) };
            }
            return false;
        }
        if let Ok(h) = h {
            let _ = unsafe { windows::Win32::Foundation::CloseHandle(h) };
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

static OPEN_HANDLE: OnceLock<usize> = OnceLock::new();

/// `--tray`: frames left to keep the window hidden. eframe shows the
/// window after its first frame whatever `with_visible` said, so it's
/// hidden again over the first few.
/// Whether the window is on screen (m5-test173): hidden in the tray, Glass
/// looks for nothing (no network browse, no checks) and so uses no CPU;
/// QUIETPC, 14 Dec: the hidden window used 3.8 % with nobody connected.
static SHOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

static HIDE_FRAMES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Opens the window when another start of Glass asks (`first_instance`).
fn listen_for_open() {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Threading::{WaitForSingleObject, INFINITE};
    let Some(&h) = OPEN_HANDLE.get() else { return };
    let _ = std::thread::Builder::new()
        .name("open-window".into())
        .spawn(move || loop {
            let r = unsafe { WaitForSingleObject(HANDLE(h as *mut _), INFINITE) };
            if r.0 != 0 {
                return;
            }
            tray_send(Msg::TrayOpen);
        });
}

fn tray_send(m: Msg) {
    if let Some(w) = TRAY_WAKE.get().and_then(|w| w.lock().ok()?.clone()) {
        w.send(m);
    }
}

/// Saved choices (`settings.txt` next to the identity).
#[derive(Clone, PartialEq)]
struct Settings {
    theme: ThemePreference,
    view: u8,
    full_colour: bool,
    /// Share the clipboard in sessions, both ways (M5c).
    clipboard: bool,
    /// Windows' shortcuts straight to the host with a keyboard hook (off:
    /// the viewer bar's Keys menu).
    hook_shortcuts: bool,
    /// Accept viewers from any address when sharing (off: the local
    /// network and VPNs only, M6b).
    anywhere: bool,
    /// Test sessions started from paired devices (ADR 0038). Off unless
    /// chosen.
    allow_tests: bool,
}

/// "Test sessions: Allow from paired devices" (ADR 0038), read when a
/// request comes (the setting may have changed since sharing started).
pub fn tests_allowed() -> bool {
    Settings::load().allow_tests
}

impl Settings {
    fn path() -> std::path::PathBuf {
        glass_core::identity::default_dir()
            .unwrap_or_default()
            .join("settings.txt")
    }

    fn load() -> Self {
        let mut s = Settings {
            theme: ThemePreference::System,
            view: MODE_FIT,
            full_colour: false,
            clipboard: true,
            hook_shortcuts: false,
            anywhere: false,
            allow_tests: false,
        };
        for line in std::fs::read_to_string(Self::path())
            .unwrap_or_default()
            .lines()
        {
            match line.split_once('=') {
                Some(("theme", "light")) => s.theme = ThemePreference::Light,
                Some(("theme", "dark")) => s.theme = ThemePreference::Dark,
                Some(("view", v)) => s.view = v.parse().unwrap_or(MODE_FIT),
                // "auto" (the 8 Dec trial, dropped: the colour is the
                // user's choice) was full colour.
                Some(("colour", v)) => s.full_colour = v != "420",
                Some(("clipboard", v)) => s.clipboard = v != "0",
                Some(("hookkeys", v)) => s.hook_shortcuts = v == "1",
                Some(("anywhere", v)) => s.anywhere = v == "1",
                Some(("tests", v)) => s.allow_tests = v == "1",
                _ => {}
            }
        }
        s
    }

    fn save(&self) {
        let theme = match self.theme {
            ThemePreference::Light => "light",
            ThemePreference::Dark => "dark",
            ThemePreference::System => "system",
        };
        let colour = if self.full_colour { "444" } else { "420" };
        let _ = std::fs::write(
            Self::path(),
            format!(
                "theme={theme}\nview={}\ncolour={colour}\nclipboard={}\nhookkeys={}\nanywhere={}\ntests={}\n",
                self.view,
                self.clipboard as u8,
                self.hook_shortcuts as u8,
                self.anywhere as u8,
                self.allow_tests as u8,
            ),
        );
    }
}

/// A device row.
#[derive(Clone)]
struct Machine {
    name: String,
    mac: bool,
    kind: &'static str,
    address: String,
    port: u16,
    paired: bool,
    version_ok: bool,
    /// A paired device not on the network now, that can be woken
    /// (Wake-on-LAN): its fingerprint, and whether it has a wired adapter.
    asleep: Option<(glass_core::identity::Fingerprint, bool)>,
}

enum Dialog {
    None,
    Pin {
        pairing: Option<Pairing>,
        host: String,
        port: u16,
        pin: String,
        name: String,
    },
    Report(String, bool),
    Settings,
    Message(String, String),
}

struct GlassApp {
    device: Arc<Device>,
    wake: Wake,
    rx: Receiver<Msg>,
    settings: Settings,
    machines: Vec<Machine>,
    last_scan: Instant,
    /// The title bar's theme as last set (`set_title_dark`).
    title_dark: Option<bool>,
    /// The window was on screen (shown and not minimised) last time.
    on_screen: bool,
    address: String,
    show_address: bool,
    /// The address being connected to (its row shows a spinner).
    connecting: Option<String>,
    /// The address being viewed (its row says Viewing, with Disconnect).
    viewing: Option<String>,
    /// The name of the machine being viewed (for the session bar).
    viewing_name: String,
    /// Someone is viewing this PC (sharing, in a session).
    viewer_on: bool,
    /// The Glass service (unattended access, M3f) and its agent's status.
    svc: super::service::State,
    /// The installed service's build and protocol, if known.
    svc_build: Option<(String, u8)>,
    svc_status: Option<super::service::Status>,
    /// The service's sharing is switched off (Share switch).
    svc_off: bool,
    upd: Upd,
    /// The virtual display driver is installed (ADR 0030).
    vdisp: bool,
    /// This window runs in a Remote Desktop session.
    remote: bool,
    notice: Option<(String, Instant)>,
    /// The last session's results (also saved next to Glass.exe), for
    /// Settings > Session results.
    last_report: Option<String>,
    sharing: Option<Arc<AtomicBool>>,
    /// Ends the current shared session (sharing goes on).
    end_session: Arc<AtomicBool>,
    share_status: String,
    /// Pairing code and the device asking.
    pin: Option<(String, String)>,
    dialog: Dialog,
    quitting: bool,
    elevated: bool,
    icon: Option<egui::TextureHandle>,
    share_h: f32,
    gear_rect: Option<Rect>,
    demo: Option<String>,
    _tray: Option<tray_icon::TrayIcon>,
    /// The tray's Quit: off while the Glass service shares this PC, so the
    /// tray icon stays while it does (m5-test174).
    tray_quit: Option<tray_icon::menu::MenuItem>,
    tray_quit_off: bool,
    shot_at: Option<Instant>,
}

fn icon_rgba(size: u32) -> Vec<u8> {
    match size {
        32 => include_bytes!("../../packaging/glass-32.rgba").to_vec(),
        _ => include_bytes!("../../packaging/glass-64.rgba").to_vec(),
    }
}

/// Opens the Glass window and runs it until Quit. `share` starts sharing
/// straight away (after "Restart as administrator").
pub fn run(share: bool, tray: bool) -> Res<()> {
    if tray {
        HIDE_FRAMES.store(5, Ordering::Relaxed);
    }
    super::d3d::init_process();
    let device = crate::device()?;
    let settings = Settings::load();
    // The service's copy of "Test sessions" (ADR 0038) follows this
    // window's saved setting each time it opens, not only on a change.
    super::service::set_tests(settings.allow_tests);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Glass")
            // `--tray` (sign-in, with the service installed): the tray icon
            // only, until it's opened.
            .with_visible(!tray)
            .with_inner_size([460.0, 700.0])
            .with_min_inner_size([400.0, 520.0])
            // COM is already multithreaded here (capture, DNS-SD); winit's
            // OLE drag and drop needs single-threaded. LATER(M5c): files.
            .with_drag_and_drop(false)
            .with_icon(egui::IconData {
                rgba: icon_rgba(64),
                width: 64,
                height: 64,
            }),
        ..Default::default()
    };
    eframe::run_native(
        "Glass",
        options,
        Box::new(move |cc| {
            let ctx = cc.egui_ctx.clone();
            style(&ctx);
            ctx.set_theme(settings.theme);
            // The title bar's theme before Windows first shows the window:
            // otherwise it shows light and Windows may not redraw it.
            let title = {
                use raw_window_handle::{HasWindowHandle, RawWindowHandle};
                match cc.window_handle().map(|h| h.as_raw()) {
                    Ok(RawWindowHandle::Win32(h)) => {
                        let hwnd = windows::Win32::Foundation::HWND(h.hwnd.get() as *mut _);
                        let dark = title_dark(settings.theme, &ctx);
                        set_title_dark(hwnd, dark);
                        keep_title_colour(hwnd);
                        Some(dark)
                    }
                    _ => None,
                }
            };
            let (tx, rx) = channel();
            let wake = Wake { tx, ctx };
            *TRAY_WAKE.get_or_init(|| Mutex::new(None)).lock().unwrap() = Some(wake.clone());
            let (tray, tray_quit) = match make_tray() {
                Some((t, q)) => (Some(t), Some(q)),
                None => (None, None),
            };
            listen_for_open();
            let _ = browse::start();
            watch_for_changes(wake.ctx.clone());
            let address = glass_core::identity::default_dir()
                .and_then(|d| std::fs::read_to_string(d.join("last-host.txt")).ok())
                .unwrap_or_default()
                .trim()
                .to_string();
            let demo = std::env::var("GLASS_DEBUG_DEMO").ok();
            let mut app = GlassApp {
                device,
                wake,
                rx,
                settings,
                machines: Vec::new(),
                last_scan: Instant::now() - Duration::from_secs(10),
                title_dark: title,
                on_screen: false,
                address,
                show_address: false,
                connecting: None,
                viewing: None,
                viewing_name: String::new(),
                viewer_on: false,
                svc: super::service::state(),
                svc_status: super::service::Status::read(),
                svc_off: super::service::sharing_off(),
                upd: Upd::Idle,
                vdisp: super::vdisplay::installed(),
                svc_build: super::service::installed_build(),
                remote: super::service::in_remote_session(),
                notice: None,
                last_report: None,
                sharing: None,
                end_session: Arc::new(AtomicBool::new(false)),
                share_status: String::new(),
                pin: None,
                dialog: Dialog::None,
                quitting: false,
                elevated: super::blocker::self_elevated(),
                icon: None,
                share_h: 0.0,
                gear_rect: None,
                _tray: tray,
                tray_quit,
                tray_quit_off: false,
                shot_at: std::env::var_os("GLASS_DEBUG_SHOT").map(|_| Instant::now()),
                demo,
            };
            if app.demo.as_deref() == Some("share") {
                app.share_status = "Waiting for a viewer \u{2026}".into();
                app.pin = Some(("482913".into(), "MacBook Air".into()));
            }
            if app.demo.as_deref() == Some("service") {
                // As QUIETPC: the service shares, a viewer is on, through Remote Desktop.
                app.svc = super::service::State::Running;
                app.svc_off = false;
                app.remote = true;
                app.svc_status = Some(super::service::Status {
                    line: "Viewer connected: \"QUIETPC22\" from 192.168.4.22 (encrypted)".into(),
                    pin: None,
                    connected: true,
                });
            }
            if app.demo.as_deref() == Some("session") {
                app.viewer_on = true;
                app.share_status =
                    "Viewer connected: \"MacBook Air\" from 192.168.4.26 (encrypted)".into();
            }
            if app.demo.as_deref() == Some("settings") {
                app.dialog = Dialog::Settings;
            }
            // An older service than this app (=oldservice, and its Settings).
            if matches!(
                app.demo.as_deref(),
                Some("oldservice" | "oldservice-settings")
            ) {
                app.svc = super::service::State::Running;
                app.svc_off = false;
                app.svc_build = Some(("m5c-test9".into(), 9));
                if app.demo.as_deref() == Some("oldservice-settings") {
                    app.dialog = Dialog::Settings;
                }
            }
            if app.demo.as_deref() == Some("report") {
                app.dialog = Dialog::Report("Glass copy check: results text".into(), false);
            }
            if share {
                app.toggle_share();
            }
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| format!("window: {e}"))?;
    browse::stop();
    Ok(())
}

// ---------------------------------------------------------------- look

/// Colours for one theme.
#[derive(Clone, Copy)]
struct Pal {
    bg: Color32,
    card: Color32,
    border: Color32,
    hover: Color32,
    strong: Color32,
    text: Color32,
    weak: Color32,
    accent: Color32,
    ok: Color32,
    warn: Color32,
    track: Color32,
    off: Color32,
    danger: Color32,
}

fn pal(dark: bool) -> Pal {
    let c = Color32::from_rgb;
    if dark {
        Pal {
            bg: c(17, 19, 23),
            card: c(27, 31, 37),
            border: c(42, 48, 57),
            hover: c(33, 39, 48),
            strong: c(238, 241, 245),
            text: c(205, 210, 218),
            weak: c(139, 149, 163),
            accent: c(76, 141, 235),
            ok: c(64, 200, 125),
            warn: c(240, 175, 60),
            track: c(37, 42, 50),
            off: c(72, 80, 92),
            danger: c(240, 105, 105),
        }
    } else {
        Pal {
            bg: c(243, 245, 248),
            card: Color32::WHITE,
            border: c(225, 229, 235),
            hover: c(241, 246, 253),
            strong: c(17, 21, 26),
            text: c(40, 46, 54),
            weak: c(100, 110, 124),
            accent: c(37, 99, 201),
            ok: c(24, 150, 82),
            warn: c(200, 125, 0),
            track: c(234, 237, 242),
            off: c(198, 204, 212),
            danger: c(200, 52, 52),
        }
    }
}

static ICONS: OnceLock<bool> = OnceLock::new();

/// A Segoe Fluent / MDL2 icon, or a plain fallback if the font is missing.
fn ic(fluent: char, fallback: &str) -> String {
    if *ICONS.get().unwrap_or(&false) {
        fluent.to_string()
    } else {
        fallback.to_string()
    }
}

fn semibold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("semibold".into()))
}

fn icon_font(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("icons".into()))
}

/// Windows' own fonts: Segoe UI (Variable on 11), Semibold for titles, and
/// Segoe Fluent Icons (MDL2 Assets on 10). egui's fonts stay as fallbacks.
fn fonts(ctx: &egui::Context) {
    let windir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into());
    let read = |names: &[&str]| {
        names
            .iter()
            .find_map(|f| std::fs::read(format!(r"{windir}\Fonts\{f}")).ok())
    };
    let mut fonts = egui::FontDefinitions::default();
    let mut put = |key: &str, bytes: Option<Vec<u8>>| -> Option<String> {
        let b = bytes?;
        fonts
            .font_data
            .insert(key.into(), Arc::new(egui::FontData::from_owned(b)));
        Some(key.to_string())
    };
    let regular = put("segoe", read(&["SegUIVar.ttf", "segoeui.ttf"]));
    let bold = put("segoe-sb", read(&["seguisb.ttf"]));
    let icons = put("icons", read(&["SegoeIcons.ttf", "segmdl2.ttf"]));
    let mut prop = fonts.families[&FontFamily::Proportional].clone();
    if let Some(r) = &regular {
        prop.insert(0, r.clone());
    }
    let mut sb = prop.clone();
    if let Some(b) = bold {
        sb.insert(0, b);
    }
    let mut ico = prop.clone();
    let _ = ICONS.set(icons.is_some());
    if let Some(i) = icons {
        ico.insert(0, i);
    }
    fonts.families.insert(FontFamily::Proportional, prop);
    fonts
        .families
        .insert(FontFamily::Name("semibold".into()), sb);
    fonts.families.insert(FontFamily::Name("icons".into()), ico);
    ctx.set_fonts(fonts);
}

fn style(ctx: &egui::Context) {
    fonts(ctx);
    for theme in [egui::Theme::Light, egui::Theme::Dark] {
        let p = pal(theme == egui::Theme::Dark);
        ctx.style_mut_of(theme, |s| {
            s.spacing.item_spacing = vec2(8.0, 8.0);
            s.spacing.button_padding = vec2(14.0, 6.0);
            s.spacing.interact_size.y = 30.0;
            for f in s.text_styles.values_mut() {
                f.size = (f.size * 1.08).round();
            }
            let v = &mut s.visuals;
            let r = CornerRadius::same(8);
            v.panel_fill = p.bg;
            v.window_fill = p.card;
            v.window_stroke = Stroke::new(1.0, p.border);
            v.window_corner_radius = CornerRadius::same(16);
            v.window_shadow = egui::Shadow {
                offset: [0, 10],
                blur: 30,
                spread: 0,
                color: Color32::from_black_alpha(if theme == egui::Theme::Dark { 120 } else { 45 }),
            };
            v.popup_shadow = v.window_shadow;
            v.extreme_bg_color = p.track;
            v.faint_bg_color = p.track;
            v.selection.bg_fill = p.accent;
            v.selection.stroke = Stroke::new(1.5, p.accent);
            v.hyperlink_color = p.accent;
            v.override_text_color = Some(p.text);
            for w in [
                &mut v.widgets.noninteractive,
                &mut v.widgets.inactive,
                &mut v.widgets.hovered,
                &mut v.widgets.active,
                &mut v.widgets.open,
            ] {
                w.corner_radius = r;
                w.fg_stroke.color = p.text;
            }
            v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, p.border);
            v.widgets.inactive.weak_bg_fill = p.track;
            v.widgets.inactive.bg_fill = p.track;
            v.widgets.inactive.bg_stroke = Stroke::NONE;
            v.widgets.hovered.weak_bg_fill = p.hover;
            v.widgets.hovered.bg_fill = p.hover;
            v.widgets.hovered.bg_stroke = Stroke::new(1.0, p.border);
            v.widgets.active.weak_bg_fill = p.border;
            v.widgets.active.bg_fill = p.border;
            v.widgets.open.weak_bg_fill = p.hover;
        });
    }
}

fn make_tray() -> Option<(tray_icon::TrayIcon, tray_icon::menu::MenuItem)> {
    use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    let menu = Menu::new();
    let open = MenuItem::with_id("open", "Open Glass", true, None);
    let share = MenuItem::with_id("share", "Share this PC / Stop sharing", true, None);
    let updates = MenuItem::with_id("updates", "Check for updates \u{2026}", true, None);
    let quit = MenuItem::with_id("quit", "Quit Glass", true, None);
    let _ = menu.append_items(&[
        &open,
        &share,
        &updates,
        &PredefinedMenuItem::separator(),
        &quit,
    ]);
    MenuEvent::set_event_handler(Some(|e: MenuEvent| {
        tray_send(match e.id.as_ref() {
            "open" => Msg::TrayOpen,
            "share" => Msg::TrayShare,
            "quit" => Msg::TrayQuit,
            "updates" => Msg::TrayCheckUpdates,
            _ => return,
        })
    }));
    tray_icon::TrayIconEvent::set_event_handler(Some(|e: tray_icon::TrayIconEvent| {
        if let tray_icon::TrayIconEvent::DoubleClick { .. } = e {
            tray_send(Msg::TrayOpen);
        }
    }));
    let icon = tray_icon::Icon::from_rgba(icon_rgba(32), 32, 32).ok()?;
    tray_icon::TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("Glass")
        .with_icon(icon)
        .build()
        .ok()
        .map(|t| (t, quit))
}

fn show(ctx: &egui::Context) {
    SHOWN.store(true, Ordering::Relaxed);
    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    // A pass once it's on screen, to set the title bar's colour again.
    ctx.request_repaint_after(Duration::from_millis(150));
}

fn save_report(file: &str, report: &str) {
    use std::io::Write;
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|p| p.to_path_buf()))
    {
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(file))
        {
            let _ = writeln!(f, "{report}");
        }
    }
}

// ---------------------------------------------------------------- behaviour

impl GlassApp {
    /// What Settings > Session results shows: this app's last session, and
    /// the service's (on a PC with the service).
    fn results_text(&self) -> String {
        // This run's last session, else the newest session log (written
        // while sessions run, so it survives Glass being closed or killed).
        let mut t = self
            .last_report
            .clone()
            .or_else(super::slog::latest)
            .unwrap_or_default();
        if self.svc != super::service::State::NotInstalled {
            let svc = std::fs::read_to_string(super::service::data_dir().join("agent-results.txt"))
                .unwrap_or_default();
            // The last session: from its last banner line on.
            if let Some(i) = svc.rfind("Glass (Windows)") {
                if !t.is_empty() {
                    t.push_str("\n\n");
                }
                t.push_str("The Glass service's last session:\n");
                t.push_str(svc[i..].trim_end());
            }
        }
        if t.is_empty() {
            "No session yet since Glass started.".into()
        } else {
            t
        }
    }

    /// The installed service's build when it differs from this app's
    /// (`None`: no service, or it matches).
    fn svc_out_of_date(&self) -> Option<String> {
        if self.svc == super::service::State::NotInstalled {
            return None;
        }
        self.svc_build
            .as_ref()
            .filter(|(b, _)| b != glass_core::BUILD)
            .map(|(b, _)| b.clone())
    }

    fn scan(&mut self) {
        self.last_scan = Instant::now();
        if self.demo.is_some() {
            let m = |name: &str, mac, address: &str, paired, version_ok| Machine {
                name: name.into(),
                mac,
                kind: if mac { "Mac" } else { "Windows PC" },
                address: address.into(),
                port: DEFAULT_PORT,
                paired,
                version_ok,
                asleep: None,
            };
            self.machines = vec![
                m("MacBook Air", true, "192.168.4.46", true, true),
                m("Studio PC", false, "192.168.4.31", false, true),
                m("Old Laptop", false, "192.168.4.80", false, false),
            ];
            return;
        }
        let mine = fingerprint_hex(&self.device.fingerprint());
        let peers = self.device.peers();
        let me = PROTOCOL_VERSION.to_string();
        let mut list: Vec<Machine> = browse::list()
            .into_iter()
            .filter_map(|f| {
                let fp = f.fp.clone().unwrap_or_default().to_lowercase();
                if !fp.is_empty() && mine.starts_with(&fp) {
                    return None; // this PC itself
                }
                let mac = f.os.as_deref() == Some("mac");
                Some(Machine {
                    paired: !fp.is_empty()
                        && peers.iter().any(|p| {
                            p.roles & ROLE_HOST != 0
                                && fingerprint_hex(&p.fingerprint).starts_with(&fp)
                        }),
                    version_ok: f.version.as_deref().is_none_or(|v| v == me),
                    mac,
                    kind: match f.os.as_deref() {
                        Some("mac") => "Mac",
                        Some("windows") => "Windows PC",
                        _ => "Glass",
                    },
                    name: f.name,
                    address: f.address,
                    port: f.port,
                    asleep: None,
                })
            })
            .collect();
        // Paired devices not on the network now, that told us how to wake
        // them (v20): a Wake row each.
        let seen: Vec<String> = browse::list()
            .into_iter()
            .filter_map(|f| f.fp.map(|s| s.to_lowercase()))
            .filter(|s| !s.is_empty())
            .collect();
        for p in peers.iter().filter(|p| p.roles & ROLE_HOST != 0) {
            let hex = fingerprint_hex(&p.fingerprint);
            if hex == mine || seen.iter().any(|s| hex.starts_with(s.as_str())) {
                continue;
            }
            if let Some(w) = glass_core::wake::info(&self.device, &p.fingerprint) {
                list.push(Machine {
                    name: p.name.clone(),
                    mac: false,
                    kind: "Not on the network now",
                    address: w.last_ip.to_string(),
                    port: DEFAULT_PORT,
                    paired: true,
                    version_ok: true,
                    asleep: Some((p.fingerprint, w.has_wired())),
                });
            }
        }
        // Ready ones first, then by name.
        list.sort_by(|a, b| {
            (
                !a.version_ok,
                a.asleep.is_some(),
                !a.paired,
                a.name.to_lowercase(),
            )
                .cmp(&(
                    !b.version_ok,
                    b.asleep.is_some(),
                    !b.paired,
                    b.name.to_lowercase(),
                ))
        });
        self.machines = list;
    }

    fn connect(&mut self, host: String, port: u16) {
        if self.connecting.is_some() {
            return;
        }
        if let Some(dir) = glass_core::identity::default_dir() {
            let a = if port == DEFAULT_PORT {
                host.clone()
            } else {
                format!("{host}:{port}")
            };
            let _ = std::fs::write(dir.join("last-host.txt"), a);
        }
        self.connecting = Some(host.clone());
        self.viewing_name = self
            .machines
            .iter()
            .find(|m| m.address == host)
            .map_or(host.clone(), |m| m.name.clone());
        self.notice = None;
        let (wake, device, s) = (
            self.wake.clone(),
            self.device.clone(),
            self.settings.clone(),
        );
        std::thread::spawn(move || connect_worker(wake, device, host, port, None, s));
    }

    fn connect_typed(&mut self) {
        let text = self.address.trim().to_string();
        if text.is_empty() {
            return;
        }
        let (h, p) = match text.rsplit_once(':') {
            Some((h, p)) if p.parse::<u16>().is_ok() => (h.to_string(), p.parse().unwrap()),
            _ => (text, DEFAULT_PORT),
        };
        // A machine's name works too (addresses change; names don't): use
        // the address it has right now.
        if let Some(m) = self
            .machines
            .iter()
            .find(|m| m.name.eq_ignore_ascii_case(&h))
        {
            let (a, port) = (m.address.clone(), m.port);
            return self.connect(a, port);
        }
        self.connect(h, p);
    }

    fn toggle_share(&mut self) {
        if self.svc != super::service::State::NotInstalled && self.sharing.is_none() {
            // With the service installed, the switch turns the service's
            // sharing on and off instead (no admin prompt; kept across
            // restarts). A fully stopped service needs starting (admin).
            let on = self.svc == super::service::State::Running && !self.svc_off;
            if on {
                super::service::set_sharing(false);
                self.svc_off = true;
            } else if self.svc == super::service::State::Running {
                super::service::set_sharing(true);
                self.svc_off = false;
            } else {
                super::service::run_elevated("on");
            }
            return;
        }
        if let Some(stop) = self.sharing.take() {
            stop.store(true, Ordering::Relaxed);
            // Wake the listener so it sees `stop`.
            let _ = std::net::TcpStream::connect_timeout(
                &std::net::SocketAddr::from(([127, 0, 0, 1], DEFAULT_PORT)),
                Duration::from_millis(500),
            );
            self.share_status = "Stopping \u{2026}".into();
            self.pin = None;
            return;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let (w1, w2, w3, w4) = (
            self.wake.clone(),
            self.wake.clone(),
            self.wake.clone(),
            self.wake.clone(),
        );
        let mut args: Vec<String> = Vec::new();
        if !self.settings.clipboard {
            args.push("--no-clipboard".into());
        }
        if self.settings.anywhere {
            args.push("--anywhere".into());
        }
        super::firewall::check_in_background();
        let ui = super::HostUi {
            event: Box::new(move |e| w1.send(Msg::Host(e))),
            line: Box::new(move |l| w2.send(Msg::HostLine(l.to_string()))),
            report: Box::new(move |r| {
                save_report("results-host.txt", r);
                w3.send(Msg::Report(r.to_string()))
            }),
            stop: stop.clone(),
            end: self.end_session.clone(),
        };
        std::thread::spawn(move || {
            let why = match super::host_with(&args, ui) {
                Ok(()) => String::new(),
                Err(e) => format!("Sharing stopped: {e}"),
            };
            w4.send(Msg::HostStopped(why));
        });
        self.sharing = Some(stop);
        self.share_status = "Waiting for a viewer \u{2026}".into();
    }

    /// "Check for updates" (ADR 0044): one request to GitHub, off the UI
    /// thread. Nothing is downloaded until "Update now".
    fn check_updates(&mut self) {
        if matches!(self.upd, Upd::Busy(_)) {
            return;
        }
        self.upd = Upd::Busy("Checking GitHub \u{2026}".into());
        let wake = self.wake.clone();
        std::thread::spawn(move || {
            wake.send(Msg::Update(match super::update::check() {
                Ok(super::update::Check::Newer(p)) => Upd::Newer(p),
                Ok(super::update::Check::Newest) => Upd::Newest,
                Err(e) => Upd::Failed(e),
            }));
        });
    }

    /// "Update now": download, check the fingerprint, unpack, install
    /// (Windows asks for administrator rights when the service is
    /// installed), then the new Glass starts and this one quits.
    fn update_now(&mut self) {
        let Upd::Newer(pick) = self.upd.clone() else {
            return;
        };
        let service = !matches!(self.svc, super::service::State::NotInstalled);
        self.upd = Upd::Busy(format!("Getting {} \u{2026}", pick.tag));
        let wake = self.wake.clone();
        std::thread::spawn(move || {
            let say = |t: &str| wake.send(Msg::Update(Upd::Busy(t.to_string())));
            let r = super::update::fetch(&pick, &say).and_then(|folder| {
                if service {
                    say("Installing (Windows asks for administrator rights) \u{2026}");
                }
                super::update::install(&folder, service)
            });
            wake.send(match r {
                Ok(exe) => Msg::UpdateReady(exe),
                Err(e) => Msg::Update(Upd::Failed(e)),
            });
        });
    }

    fn quit(&mut self, ctx: &egui::Context) {
        self.quitting = true;
        if self.sharing.is_some() {
            self.toggle_share(); // closes once the host has stopped
        } else {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn handle(&mut self, ctx: &egui::Context, m: Msg) {
        match m {
            Msg::AskPin(p, host, port) => {
                self.dialog = Dialog::Pin {
                    name: p.host_name().to_string(),
                    pairing: Some(p),
                    host,
                    port,
                    pin: String::new(),
                };
                show(ctx);
            }
            Msg::Failed(e) => {
                self.connecting = None;
                self.viewing = None;
                self.dialog = Dialog::Message("Couldn\u{2019}t connect".into(), e);
                show(ctx);
            }
            Msg::Report(r) => {
                // No pop-up: they're saved, and one click away in Settings.
                self.connecting = None;
                self.viewing = None;
                self.notice = Some((
                    "Session ended. Its results: Settings \u{203A} Session results.".into(),
                    Instant::now(),
                ));
                self.last_report = Some(r);
                show(ctx);
            }
            Msg::Reconnecting => {
                self.notice = Some((
                    "The connection dropped: reconnecting \u{2026}".into(),
                    Instant::now(),
                ));
            }
            Msg::Status(s) => {
                // Connected: the row being connected now says Viewing (and
                // still does after a reconnect).
                if let Some(c) = self.connecting.take() {
                    self.viewing = Some(c);
                }
                self.notice = Some((s, Instant::now()));
            }
            Msg::Host(e) => self.host_event(ctx, e),
            Msg::HostLine(l) => {
                let l = l.trim();
                if [
                    "Viewer connected",
                    "Input blocked",
                    "Input works",
                    "Viewer switched",
                    "Waiting for a viewer",
                    "Session ended",
                ]
                .iter()
                .any(|p| l.starts_with(p))
                {
                    self.share_status = l.to_string();
                }
                if l.starts_with("Viewer connected") {
                    self.viewer_on = true;
                } else if l.starts_with("Session ended") || l.starts_with("Waiting for a viewer") {
                    self.viewer_on = false;
                }
            }
            Msg::HostStopped(why) => {
                self.viewer_on = false;
                self.sharing = None;
                self.pin = None;
                self.share_status = why;
                if self.quitting {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
            Msg::TrayOpen => {
                HIDE_FRAMES.store(0, Ordering::Relaxed);
                show(ctx)
            }
            Msg::TrayShare => self.toggle_share(),
            Msg::TrayQuit if !self.tray_quit_off => self.quit(ctx),
            Msg::TrayQuit => {}
            Msg::Exit => self.quit(ctx),
            Msg::TrayCheckUpdates => {
                HIDE_FRAMES.store(0, Ordering::Relaxed);
                show(ctx);
                self.dialog = Dialog::Settings;
                self.check_updates();
            }
            Msg::Update(u) => self.upd = u,
            Msg::UpdateReady(exe) => match super::update::start(&exe) {
                Ok(()) => {
                    // The new one waits for this one (`--restarted`).
                    self.quitting = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                Err(e) => self.upd = Upd::Failed(e),
            },
        }
    }

    fn host_event(&mut self, ctx: &egui::Context, e: HostEvent) {
        match e {
            HostEvent::PairingPin { device, pin, .. } => {
                self.pin = Some((pin.to_string(), device.to_string()));
                show(ctx);
            }
            HostEvent::Paired { device } => {
                self.pin = None;
                self.share_status = format!("Paired with \u{201C}{device}\u{201D}");
            }
            HostEvent::WrongPin { device, left } => {
                self.share_status =
                    format!("Wrong code from \u{201C}{device}\u{201D} \u{00B7} {left} tries left")
            }
            HostEvent::PairingLocked => {
                self.pin = None;
                self.share_status =
                    "Too many wrong codes: pairing is off until sharing restarts".into();
            }
            HostEvent::Refused { addr, .. } => {
                self.share_status = format!("Refused an unpaired device ({})", addr.ip())
            }
            HostEvent::Denied { device } => {
                self.share_status = format!("Did not allow \u{201C}{device}\u{201D}")
            }
            HostEvent::Loop { device } => {
                self.share_status =
                    format!("Refused \u{201C}{device}\u{201D}: this PC is viewing it (a loop)")
            }
        }
    }
}

/// Connects (pairing first if needed, PIN from the UI), then views.
fn connect_worker(
    wake: Wake,
    device: Arc<Device>,
    host: String,
    port: u16,
    pin: Option<(Pairing, String)>,
    s: Settings,
) {
    if let Some((p, pin)) = pin {
        if let Err(e) = p.finish(&pin) {
            return wake.send(Msg::Failed(match e {
                ConnectError::WrongPin => {
                    "That code wasn\u{2019}t right (or it expired). Connect again for a new one."
                        .into()
                }
                e => format!("{host}: {e}"),
            }));
        }
    }
    let prep = match viewer::prepare(s.view, s.full_colour) {
        Ok(p) => p,
        Err(e) => return wake.send(Msg::Failed(format!("Can\u{2019}t start the viewer: {e}"))),
    };
    match Client::connect_with(&device, &host, port, prep.hello) {
        Ok(first) => {
            // When the connection drops without the host ending it (its agent
            // restarted, a Wi-Fi blip), reconnect quietly for up to 15 s and
            // carry on in the same view; only a real end shows the results.
            let (mut next, mut reports) = (Some((first, prep)), String::new());
            while let Some((c, prep)) = next.take() {
                wake.send(Msg::Status(format!(
                    "Viewing \u{201C}{}\u{201D}",
                    c.peer().name
                )));
                let opts = viewer::Options {
                    windowed: false,
                    seconds: None,
                    rule: None,
                    full_colour: s.full_colour,
                    clipboard: s.clipboard,
                    hook_shortcuts: s.hook_shortcuts,
                    variable_refresh: false,
                    pace: false,
                    scorecard: false,
                    photos: None,
                    sound_on_host: false,
                    // On: it only acts while a game holds the pointer (8 Dec).
                    game_mouse: true,
                    // The sound buffer adjusts by itself (8 Dec, ADR 0040).
                    sound_steady: false,
                    sound_auto: true,
                    wifi_pauses: 1, // wait them out
                    test_id: None,
                };
                let (report, m) = match viewer::run(c, prep, opts, &crate::banner()) {
                    Ok(r) => r,
                    Err(e) => return wake.send(Msg::Failed(format!("The viewer stopped: {e}"))),
                };
                save_report("results-viewer.txt", &report);
                reports.push_str(&report);
                let mode = m;
                if !report.contains("(ended: the connection to the host dropped") {
                    break;
                }
                wake.send(Msg::Reconnecting);
                let until = Instant::now() + Duration::from_secs(15);
                while next.is_none() && Instant::now() < until {
                    std::thread::sleep(Duration::from_secs(1));
                    let Ok(prep) = viewer::prepare(mode, s.full_colour) else {
                        continue;
                    };
                    if let Ok(c) = Client::connect_with(&device, &host, port, prep.hello) {
                        reports.push_str("(reconnected after the connection dropped)\n\n");
                        next = Some((c, prep));
                    }
                }
                if next.is_none() {
                    reports.push_str("(couldn\u{2019}t reconnect within 15 s)\n");
                }
            }
            wake.send(Msg::Report(reports));
        }
        Err(ConnectError::NotPaired) => match pair_begin(&device, &host, port) {
            Ok(p) => wake.send(Msg::AskPin(p, host, port)),
            Err(e) => wake.send(Msg::Failed(format!("{host}: {e}"))),
        },
        Err(e) => wake.send(Msg::Failed(format!("{host}: {e}"))),
    }
}

// ---------------------------------------------------------------- widgets

fn card(ui: &mut egui::Ui, p: &Pal, add: impl FnOnce(&mut egui::Ui)) -> Rect {
    egui::Frame::new()
        .fill(p.card)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(Margin::same(16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .response
        .rect
}

fn accent_button(text: &str, p: &Pal) -> egui::Button<'static> {
    egui::Button::new(
        RichText::new(text.to_string())
            .font(semibold(14.0))
            .color(Color32::WHITE),
    )
    .fill(p.accent)
    .stroke(Stroke::NONE)
    .corner_radius(CornerRadius::same(8))
    .min_size(vec2(96.0, 34.0))
}

fn plain_button(text: &str, p: &Pal) -> egui::Button<'static> {
    egui::Button::new(RichText::new(text.to_string()).color(p.text))
        .fill(p.track)
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::same(8))
        .min_size(vec2(84.0, 34.0))
}

fn icon_button(ui: &mut egui::Ui, glyph: &str, tip: &str, p: &Pal) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(34.0, 34.0), Sense::click());
    let h = ui.ctx().animate_bool_responsive(resp.id, resp.hovered());
    ui.painter().rect_filled(rect, 8, p.track.gamma_multiply(h));
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        glyph,
        icon_font(16.0),
        p.text,
    );
    resp.on_hover_text(tip)
        .on_hover_cursor(CursorIcon::PointingHand)
}

/// An on/off switch.
fn toggle(ui: &mut egui::Ui, on: bool, p: &Pal) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(46.0, 26.0), Sense::click());
    let t = ui.ctx().animate_bool_responsive(resp.id, on);
    let painter = ui.painter();
    painter.rect_filled(rect, 13, p.off.lerp_to_gamma(p.accent, t));
    let x = egui::lerp(rect.left() + 13.0..=rect.right() - 13.0, t);
    painter.circle_filled(
        pos2(x, rect.center().y + 0.5),
        10.0,
        Color32::from_black_alpha(30),
    );
    painter.circle_filled(pos2(x, rect.center().y), 10.0, Color32::WHITE);
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// A pill-shaped segmented control. True if the value changed.
fn segmented<T: PartialEq + Copy>(
    ui: &mut egui::Ui,
    value: &mut T,
    opts: &[(T, &str)],
    p: &Pal,
) -> bool {
    let mut changed = false;
    // Equal segments across the full width.
    let w = ((ui.available_width() - 6.0 - 2.0 * (opts.len() as f32 - 1.0)) / opts.len() as f32)
        .floor();
    egui::Frame::new()
        .fill(p.track)
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::same(3))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            // The same border width and no growth in every state, so the
            // padding egui works out doesn't change on hover or press.
            let wv = &mut ui.visuals_mut().widgets;
            for s in [&mut wv.inactive, &mut wv.hovered, &mut wv.active] {
                s.bg_stroke.width = 1.0;
                s.expansion = 0.0;
            }
            ui.horizontal(|ui| {
                for (v, label) in opts {
                    let sel = *value == *v;
                    let b = egui::Button::new(RichText::new(*label).color(if sel {
                        p.strong
                    } else {
                        p.weak
                    }))
                    .fill(if sel { p.card } else { Color32::TRANSPARENT })
                    // Always a 1-pixel border (clear when not chosen): egui
                    // trims the padding by the hover border's width, and a
                    // border of another width made hovering shift the text
                    // below by a pixel.
                    .stroke(Stroke::new(
                        1.0,
                        if sel { p.border } else { Color32::TRANSPARENT },
                    ))
                    .corner_radius(CornerRadius::same(8))
                    .min_size(vec2(w, 28.0));
                    if ui.add(b).clicked() && !sel {
                        *value = *v;
                        changed = true;
                    }
                }
            });
        });
    changed
}

/// A monitor (PC) or a laptop (Mac), line-drawn around `c`.
fn device_glyph(painter: &egui::Painter, c: egui::Pos2, mac: bool, col: Color32) {
    let s = Stroke::new(1.8, col);
    if mac {
        let scr = Rect::from_center_size(c + vec2(0.0, -2.5), vec2(24.0, 16.0));
        painter.rect_stroke(scr, 2.5, s, StrokeKind::Inside);
        painter.line_segment(
            [c + vec2(-15.0, 8.0), c + vec2(15.0, 8.0)],
            Stroke::new(2.4, col),
        );
    } else {
        let scr = Rect::from_center_size(c + vec2(0.0, -3.5), vec2(26.0, 17.0));
        painter.rect_stroke(scr, 2.5, s, StrokeKind::Inside);
        painter.line_segment([c + vec2(0.0, 5.0), c + vec2(0.0, 9.0)], s);
        painter.line_segment([c + vec2(-6.5, 9.5), c + vec2(6.5, 9.5)], s);
    }
}

fn section(ui: &mut egui::Ui, text: &str, p: &Pal) {
    ui.label(RichText::new(text).font(semibold(14.0)).color(p.strong));
}

fn modal(id: &str, p: &Pal) -> egui::Modal {
    egui::Modal::new(egui::Id::unique(id))
        .backdrop_color(Color32::from_black_alpha(110))
        .frame(
            egui::Frame::new()
                .fill(p.card)
                .stroke(Stroke::new(1.0, p.border))
                .corner_radius(CornerRadius::same(16))
                .inner_margin(Margin::same(22))
                .shadow(egui::Shadow {
                    offset: [0, 12],
                    blur: 36,
                    spread: 0,
                    color: Color32::from_black_alpha(80),
                }),
        )
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}\u{2026}", s.chars().take(max - 1).collect::<String>())
    }
}

// ---------------------------------------------------------------- the window

impl GlassApp {
    fn header(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, p: &Pal) {
        ui.horizontal(|ui| {
            if let Some(t) = &self.icon {
                ui.add(
                    egui::Image::from_texture(egui::load::SizedTexture::from_handle(t))
                        .fit_to_exact_size(vec2(42.0, 42.0)),
                );
            }
            ui.add_space(2.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.label(RichText::new("Glass").font(semibold(22.0)).color(p.strong));
                ui.label(
                    RichText::new(format!("This PC \u{00B7} {}", self.device.name))
                        .size(13.0)
                        .color(p.weak),
                );
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                let gear = icon_button(ui, &ic('\u{E713}', "\u{2699}"), "Settings", p);
                self.gear_rect = Some(gear.rect);
                if gear.clicked() {
                    // The gear toggles the settings panel (as on the Mac).
                    self.dialog = if matches!(self.dialog, Dialog::Settings) {
                        Dialog::None
                    } else {
                        Dialog::Settings
                    };
                }
                let dark = ui.visuals().dark_mode;
                let (glyph, tip) = if dark {
                    (ic('\u{E706}', "\u{2600}"), "Switch to light")
                } else {
                    (ic('\u{E708}', "\u{263E}"), "Switch to dark")
                };
                if icon_button(ui, &glyph, tip, p).clicked() {
                    self.settings.theme = if dark {
                        ThemePreference::Light
                    } else {
                        ThemePreference::Dark
                    };
                    ctx.set_theme(self.settings.theme);
                    self.settings.save();
                }
            });
        });
    }

    /// One device: click anywhere to connect. True if clicked.
    fn machine_row(&self, ui: &mut egui::Ui, m: &Machine, p: &Pal) -> bool {
        let busy_here = self.connecting.as_deref() == Some(m.address.as_str());
        let viewing = self.viewing.as_deref() == Some(m.address.as_str());
        // One session at a time: while viewing, only that row is live (it
        // disconnects).
        let enabled =
            viewing || (m.version_ok && self.connecting.is_none() && self.session().is_none());
        let (rect, resp) = ui.allocate_exact_size(
            vec2(ui.available_width(), 70.0),
            if enabled {
                Sense::click()
            } else {
                Sense::hover()
            },
        );
        let h = ui
            .ctx()
            .animate_bool_responsive(resp.id.with("hover"), resp.hovered() && enabled);
        let painter = ui.painter();
        painter.rect_filled(rect, 14, p.card.lerp_to_gamma(p.hover, h));
        painter.rect_stroke(
            rect,
            14,
            Stroke::new(1.0, p.border.lerp_to_gamma(p.accent.gamma_multiply(0.7), h)),
            StrokeKind::Inside,
        );
        let fade = if m.version_ok && (enabled || busy_here) {
            1.0
        } else {
            0.5
        };
        let tile =
            Rect::from_center_size(pos2(rect.left() + 38.0, rect.center().y), vec2(44.0, 44.0));
        painter.rect_filled(tile, 11, p.accent.gamma_multiply(0.13 * fade));
        device_glyph(painter, tile.center(), m.mac, p.accent.gamma_multiply(fade));
        let x = tile.right() + 14.0;
        painter.text(
            pos2(x, rect.center().y - 10.0),
            Align2::LEFT_CENTER,
            truncate(&m.name, 26),
            semibold(16.0),
            p.strong.gamma_multiply(fade),
        );
        painter.text(
            pos2(x, rect.center().y + 11.0),
            Align2::LEFT_CENTER,
            format!("{} \u{00B7} {}", m.kind, m.address),
            FontId::proportional(13.0),
            p.weak,
        );
        let right = pos2(rect.right() - 16.0, rect.center().y);
        if busy_here {
            let r = Rect::from_center_size(right - vec2(10.0, 0.0), vec2(20.0, 20.0));
            ui.put(r, egui::Spinner::new().size(20.0).color(p.accent));
        } else {
            // Status, crossfading to a Connect pill on hover.
            let (dot, label) = if viewing {
                (p.ok, "Viewing")
            } else if !m.version_ok {
                (p.weak, "Update Glass")
            } else if m.asleep.is_some() {
                (p.weak, "Not available")
            } else if m.paired {
                (p.ok, "Ready")
            } else {
                (p.warn, "Pair")
            };
            let a = 1.0 - h;
            if a > 0.01 {
                let r = painter.text(
                    right,
                    Align2::RIGHT_CENTER,
                    label,
                    FontId::proportional(13.0),
                    p.weak.gamma_multiply(a),
                );
                painter.circle_filled(pos2(r.left() - 9.0, right.y), 4.0, dot.gamma_multiply(a));
            }
            if h > 0.01 {
                let action = if viewing {
                    "Disconnect"
                } else if m.asleep.is_some() {
                    "Wake"
                } else {
                    "Connect"
                };
                let g = painter.layout_no_wrap(action.to_string(), semibold(13.0), Color32::WHITE);
                let pill = Rect::from_min_max(
                    pos2(right.x - g.size().x - 28.0, right.y - 15.0),
                    pos2(right.x, right.y + 15.0),
                );
                let fill = if viewing { p.danger } else { p.accent };
                painter.rect_filled(pill, 15, fill.gamma_multiply(h));
                painter.text(
                    pill.center(),
                    Align2::CENTER_CENTER,
                    action,
                    semibold(13.0),
                    Color32::WHITE.gamma_multiply(h),
                );
            }
        }
        let resp = if enabled {
            resp.on_hover_cursor(CursorIcon::PointingHand)
        } else if !m.version_ok {
            resp.on_hover_text(
                "This device runs a different version of Glass. Install the same build on both.",
            )
        } else {
            resp
        };
        resp.clicked()
    }

    fn empty_state(&self, ui: &mut egui::Ui, p: &Pal) {
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 210.0), Sense::hover());
        let painter = ui.painter();
        painter.rect_filled(rect, 14, p.card);
        painter.rect_stroke(rect, 14, Stroke::new(1.0, p.border), StrokeKind::Inside);
        let c = pos2(rect.center().x, rect.top() + 78.0);
        // During a session it's still (no searching animation) and says so.
        let svc_connected = self.svc_status.as_ref().is_some_and(|s| s.connected);
        let in_session = self.viewing.is_some() || self.viewer_on || svc_connected;
        let col = if in_session { p.ok } else { p.accent };
        if !in_session {
            let t = ui.input(|i| i.time) as f32;
            for i in 0..3 {
                let phase = (t * 0.45 + i as f32 / 3.0).fract();
                painter.circle_stroke(
                    c,
                    24.0 + phase * 44.0,
                    Stroke::new(1.5, p.accent.gamma_multiply((1.0 - phase) * 0.55)),
                );
            }
        }
        painter.circle_filled(c, 24.0, col.gamma_multiply(0.14));
        device_glyph(painter, c, false, col);
        let (title, sub) = if in_session {
            (
                "In a session".to_string(),
                "Other devices appear here when the session ends.".to_string(),
            )
        } else {
            (
                "Looking for devices \u{2026}".to_string(),
                "Turn on sharing on your Mac or PC and it appears here.".to_string(),
            )
        };
        painter.text(
            pos2(c.x, rect.top() + 150.0),
            Align2::CENTER_CENTER,
            title,
            semibold(15.0),
            p.strong,
        );
        painter.text(
            pos2(c.x, rect.top() + 174.0),
            Align2::CENTER_CENTER,
            sub,
            FontId::proportional(13.0),
            p.weak,
        );
        if !in_session {
            ui.ctx().request_repaint_after(Duration::from_millis(33));
        }
    }

    /// The session bar's button. Viewing: Disconnect (leave). Being
    /// viewed: Stop sharing ends only that viewer's session; Allow
    /// connections stays on (the user's call, m4-test6). The host says Bye,
    /// so the viewer doesn't reconnect by itself.
    fn end_session(&mut self) {
        if self.viewing.is_some() {
            disconnect_viewer();
        } else if self.sharing.is_some() {
            self.end_session.store(true, Ordering::Relaxed);
        } else if self.svc == super::service::State::Running {
            let _ = super::service::request_end();
        }
    }

    /// The session this window is in, if any: what to say and the button.
    fn session(&self) -> Option<(String, &'static str)> {
        // "Viewer connected: \"NAME\" from 1.2.3.4 (encrypted)" -> NAME
        let who =
            |line: &str| -> String { line.split('"').nth(1).unwrap_or("A device").to_string() };
        if self.viewing.is_some() {
            Some((
                format!("Viewing \u{201C}{}\u{201D}", self.viewing_name),
                "Disconnect",
            ))
        } else if self.viewer_on {
            Some((
                format!(
                    "\u{201C}{}\u{201D} is viewing this PC",
                    who(&self.share_status)
                ),
                "Stop sharing",
            ))
        } else {
            let s = self.svc_status.as_ref().filter(|s| s.connected)?;
            Some((
                format!("\u{201C}{}\u{201D} is viewing this PC", who(&s.line)),
                "Stop sharing",
            ))
        }
    }

    /// A bar at the top for the whole session, with the way out.
    fn session_bar(&mut self, ui: &mut egui::Ui, p: &Pal) {
        let Some((title, button)) = self.session() else {
            return;
        };
        let mut end = false;
        egui::Frame::new()
            .fill(p.ok.gamma_multiply(0.12))
            .stroke(Stroke::new(1.0, p.ok.gamma_multiply(0.5)))
            .corner_radius(CornerRadius::same(14))
            .inner_margin(Margin::symmetric(16, 12))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let (dot, _) = ui.allocate_exact_size(vec2(10.0, 36.0), Sense::hover());
                    ui.painter().circle_filled(dot.center(), 5.0, p.ok);
                    ui.add_space(4.0);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 1.0;
                        ui.label(
                            RichText::new(truncate(&title, 34))
                                .font(semibold(15.0))
                                .color(p.strong),
                        );
                        ui.label(
                            RichText::new("Encrypted \u{00B7} one session at a time")
                                .size(12.5)
                                .color(p.weak),
                        );
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let b = egui::Button::new(
                            RichText::new(button)
                                .font(semibold(13.5))
                                .color(Color32::WHITE),
                        )
                        .fill(p.danger)
                        .stroke(Stroke::NONE)
                        .corner_radius(CornerRadius::same(8))
                        .min_size(vec2(110.0, 32.0));
                        if ui.add(b).clicked() {
                            end = true;
                        }
                    });
                });
            });
        if end {
            self.end_session();
        }
    }

    fn share_card(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, p: &Pal) {
        let svc_installed = self.svc != super::service::State::NotInstalled;
        let svc_on = self.svc == super::service::State::Running && !self.svc_off;
        let on = svc_on || self.sharing.is_some() || self.demo.as_deref() == Some("share");
        ui.horizontal(|ui| {
            let (tile, _) = ui.allocate_exact_size(vec2(44.0, 44.0), Sense::hover());
            let col = if on { p.ok } else { p.weak };
            ui.painter().rect_filled(tile, 11, col.gamma_multiply(0.14));
            device_glyph(ui.painter(), tile.center(), false, col);
            ui.add_space(4.0);
            // The text gets what's left beside the switch, and is cut off
            // neatly rather than running under it.
            let text_w = (ui.available_width() - 62.0).max(80.0);
            ui.allocate_ui_with_layout(vec2(text_w, 46.0), Layout::top_down(Align::Min), |ui| {
                ui.set_max_width(text_w);
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    ui.label(
                        RichText::new("Allow connections")
                            .font(semibold(16.0))
                            .color(p.strong),
                    );
                    if svc_installed {
                        egui::Frame::new()
                            .fill((if svc_on { p.ok } else { p.weak }).gamma_multiply(0.15))
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(Margin::symmetric(7, 1))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new("Service")
                                        .size(11.5)
                                        .color(if svc_on { p.ok } else { p.weak }),
                                );
                            });
                    }
                });
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let (dot, _) = ui.allocate_exact_size(vec2(8.0, 14.0), Sense::hover());
                    ui.painter()
                        .circle_filled(dot.center(), 4.0, if on { p.ok } else { p.off });
                    // "Viewer connected: "NAME" from ..." reads as "NAME is viewing".
                    let short = |line: &str| -> String {
                        if line.starts_with("Viewer connected") {
                            let who = line.split('"').nth(1).unwrap_or("A device");
                            format!("\u{201C}{who}\u{201D} is viewing")
                        } else {
                            line.to_string()
                        }
                    };
                    // Whether others may connect (the door), not who is
                    // connected: that's the session bar at the top. Only
                    // warnings about sharing show here.
                    let warning = ["Input blocked", "Wrong code", "Too many", "Refused", "Did not allow", "Sharing stopped"]
                        .iter()
                        .any(|w| self.share_status.starts_with(w));
                    let text = if warning {
                        short(&self.share_status)
                    } else if svc_on {
                        "Open at all times, even when locked".to_string()
                    } else if on {
                        // Whether the other devices can find this PC by name.
                        match super::mdns::listed_at() {
                            Some(Some(ip)) => format!(
                                "Open to your paired devices \u{00B7} visible on the network at {ip}"
                            ),
                            Some(None) => {
                                "Open to your paired devices \u{00B7} visible on the network".to_string()
                            }
                            None => "Open to your paired devices \u{00B7} not listed on the network yet (type this PC's address on the other device)".to_string(),
                        }
                    } else {
                        "Closed \u{00B7} nobody can connect".to_string()
                    };
                    ui.add(egui::Label::new(RichText::new(text).size(13.0).color(p.weak)).truncate());
                    if on && !svc_on && super::firewall::public_open() == Some(true) {
                        ui.add(
                            egui::Label::new(
                                RichText::new("Windows Firewall also lets Glass in on public networks: Settings \u{2192} Network says how to limit it.")
                                    .size(12.0)
                                    .color(p.warn),
                            )
                            .wrap(),
                        );
                    }
                });
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if svc_installed {
                    // The switch turns the service's sharing on and off.
                    if toggle(ui, svc_on, p)
                        .on_hover_text("Open: your paired devices can connect at any time, including the lock screen and UAC prompts (the Glass service). Closed: nobody can (it stays closed after a restart).")
                        .clicked()
                    {
                        self.toggle_share();
                    }
                } else {
                    let r = toggle(ui, on, p);
                    let blocked = !on && self.viewing.is_some();
                    let r = if blocked {
                        r.on_hover_text("Not while you\u{2019}re viewing another device: one session at a time.")
                    } else {
                        r
                    };
                    if r.clicked() && self.demo.is_none() && !blocked {
                        self.toggle_share();
                    }
                }
            });
        });
        let pin = if svc_on {
            self.svc_status.as_ref().and_then(|s| s.pin.clone())
        } else {
            self.pin.clone()
        };
        if let Some((digits, who)) = &pin {
            ui.add_space(6.0);
            ui.separator();
            ui.add_space(4.0);
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new(format!(
                        "Pairing code for \u{201C}{}\u{201D}",
                        truncate(who, 28)
                    ))
                    .font(semibold(14.0))
                    .color(p.strong),
                );
                ui.label(
                    RichText::new("Type it on that device. Pair only your own devices.")
                        .size(12.5)
                        .color(p.weak),
                );
            });
            ui.add_space(6.0);
            let (tw, th, gap, mid) = (38.0, 50.0, 7.0, 14.0);
            let n = digits.chars().count() as f32;
            let total = n * tw + (n - 1.0) * gap + mid - gap;
            let (row, _) = ui.allocate_exact_size(vec2(ui.available_width(), th), Sense::hover());
            let mut x = row.center().x - total / 2.0;
            for (i, ch) in digits.chars().enumerate() {
                if i == 3 {
                    x += mid - gap;
                }
                let r = Rect::from_min_size(pos2(x, row.top()), vec2(tw, th));
                ui.painter().rect_filled(r, 9, p.track);
                ui.painter().text(
                    r.center(),
                    Align2::CENTER_CENTER,
                    ch,
                    semibold(26.0),
                    p.strong,
                );
                x += tw + gap;
            }
            ui.add_space(2.0);
        }
        if let Some(old) = self.svc_out_of_date() {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.label(
                    RichText::new(ic('\u{E7BA}', "\u{26A0}"))
                        .font(icon_font(12.0))
                        .color(p.danger),
                );
                ui.label(
                    RichText::new(format!(
                        "The Glass service is build {old}, but this app is {}.",
                        glass_core::BUILD
                    ))
                    .size(12.5)
                    .color(p.text),
                );
                if ui
                    .add(
                        egui::Button::new(RichText::new("Update it").size(12.5).color(p.accent))
                            .frame(false),
                    )
                    .on_hover_cursor(CursorIcon::PointingHand)
                    .clicked()
                {
                    super::service::run_elevated("install");
                }
            });
        }
        if self.remote {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.label(
                    RichText::new(ic('\u{E7BA}', "\u{26A0}"))
                        .font(icon_font(12.0))
                        .color(p.warn),
                );
                if svc_on {
                    ui.label(
                        RichText::new("You\u{2019}re using this PC through Remote Desktop. Viewers see its own screen, which stays locked until you sign in there.")
                            .size(12.5)
                            .color(p.weak),
                    );
                } else {
                    ui.label(
                        RichText::new("You\u{2019}re using this PC through Remote Desktop: Glass can\u{2019}t show this session.")
                            .size(12.5)
                            .color(p.weak),
                    );
                    let link = ui.add(
                        egui::Label::new(
                            RichText::new("Move it to the PC\u{2019}s screen")
                                .size(12.5)
                                .color(p.accent),
                        )
                        .sense(Sense::click()),
                    );
                    if link
                        .on_hover_text("Runs tscon as administrator: Remote Desktop disconnects and this session carries on, unlocked, on the PC\u{2019}s own screen, where Glass can show it.")
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .clicked()
                    {
                        super::service::move_session_to_console();
                    }
                }
            });
        }
        if on && !svc_on && !self.elevated {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.label(
                    RichText::new(ic('\u{E7BA}', "\u{26A0}"))
                        .font(icon_font(12.0))
                        .color(p.warn),
                );
                ui.label(
                    RichText::new(
                        "Admin windows (Task Manager, installers) ignore remote control.",
                    )
                    .size(12.5)
                    .color(p.weak),
                );
                let link = ui.add(
                    egui::Label::new(
                        RichText::new("Restart as administrator")
                            .size(12.5)
                            .color(p.accent),
                    )
                    .sense(Sense::click()),
                );
                if link.on_hover_cursor(CursorIcon::PointingHand).clicked()
                    && restart_elevated(true)
                {
                    self.quit(ctx);
                }
            });
        }
    }
}

impl eframe::App for GlassApp {
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        if HIDE_FRAMES.load(Ordering::Relaxed) > 0 {
            HIDE_FRAMES.fetch_sub(1, Ordering::Relaxed);
            SHOWN.store(false, Ordering::Relaxed);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        while let Ok(m) = self.rx.try_recv() {
            self.handle(ctx, m);
        }
        // The title bar follows the theme: set before the window first
        // shows, and again whenever the theme changes (the sun/moon button,
        // Settings, Windows' own for System). See `set_title_dark`.
        // Back on screen (from the tray, or minimised): set again, as
        // Windows drew it in the wrong colour after the tray (m5-test99).
        let hwnd = frame_hwnd(frame);
        let on_screen = hwnd.is_some_and(|h| unsafe {
            use windows::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindowVisible};
            IsWindowVisible(h).as_bool() && !IsIconic(h).as_bool()
        });
        if on_screen && !self.on_screen {
            self.title_dark = None;
        }
        self.on_screen = on_screen;
        let dark = title_dark(self.settings.theme, ctx);
        if self.title_dark != Some(dark) {
            if let Some(h) = hwnd {
                set_title_dark(h, dark);
                self.title_dark = Some(dark);
            }
        }
        // Closing the window while sharing keeps Glass in the tray; so
        // does it while the Glass service shares this PC (m5-test149: a
        // test's keys closed the window on QUIETPC and Glass was gone, tray
        // and all). Quit Glass from the tray menu.
        let shared = self.sharing.is_some()
            || (self.demo.is_none()
                && matches!(self.svc, super::service::State::Running)
                && !self.svc_off);
        let svc_shares = self.demo.is_none()
            && matches!(self.svc, super::service::State::Running)
            && !self.svc_off;
        if svc_shares != self.tray_quit_off {
            self.tray_quit_off = svc_shares;
            if let Some(q) = &self.tray_quit {
                q.set_enabled(!svc_shares);
                q.set_text(if svc_shares {
                    "Quit Glass (turn off Allow connections first)"
                } else {
                    "Quit Glass"
                });
            }
        }
        if ctx.input(|i| i.viewport().close_requested()) && shared && !self.quitting {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            SHOWN.store(false, Ordering::Relaxed);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }
        if self.last_scan.elapsed() > Duration::from_millis(1000) {
            self.scan();
            if self.demo.is_none() {
                self.svc = super::service::state();
                self.svc_off = super::service::sharing_off();
                self.svc_build = super::service::installed_build();
                self.vdisp = super::vdisplay::installed();
            }
            self.svc_status = if self.demo.as_deref() == Some("service") {
                self.svc_status.clone()
            } else if self.svc == super::service::State::Running {
                super::service::Status::read()
            } else {
                None
            };
        }
        // No timed repaint (m5-test146): `watch_for_changes` wakes it when
        // what it shows changed. Each pass redraws the whole window, and a
        // Glass window left open on QUIETPC redrew ~1.3 times a second,
        // 10 % or more of the screen, so its GPU never idled while viewed.
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let p = pal(ui.visuals().dark_mode);
        if self.icon.is_none() {
            self.icon = Some(ctx.load_texture(
                "glass-icon",
                egui::ColorImage::from_rgba_unmultiplied([64, 64], &icon_rgba(64)),
                egui::TextureOptions::LINEAR,
            ));
        }

        egui::Frame::new()
            .fill(p.bg)
            .inner_margin(Margin {
                left: 22,
                right: 22,
                top: 18,
                bottom: 18,
            })
            .show(ui, |ui| {
                ui.set_min_size(ui.available_size());
                self.header(ui, &ctx, &p);
                ui.add_space(16.0);
                if self.session().is_some() {
                    self.session_bar(ui, &p);
                    ui.add_space(12.0);
                }

                // Devices.
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("CONNECT TO")
                            .font(semibold(12.0))
                            .color(p.weak),
                    );
                    if !self.machines.is_empty() {
                        ui.label(
                            RichText::new(self.machines.len().to_string())
                                .size(12.0)
                                .color(p.weak),
                        );
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if icon_button(ui, &ic('\u{E72C}', "\u{21BB}"), "Look again", &p).clicked()
                        {
                            let _ = browse::start();
                            self.scan();
                        }
                    });
                });
                let list_h = (ui.available_height() - self.share_h - 64.0).max(90.0);
                let mut go = None;
                egui::ScrollArea::vertical()
                    .max_height(list_h)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        if self.machines.is_empty() {
                            self.empty_state(ui, &p);
                        }
                        for m in &self.machines {
                            if self.machine_row(ui, m, &p) {
                                go = Some((m.address.clone(), m.port, m.asleep, m.name.clone()));
                            }
                        }
                    });
                if let Some((h, port, asleep, name)) = go {
                    if let Some((fp, wired)) = asleep {
                        // Wake-on-LAN: the magic packet; its row turns
                        // back into a Connect row when it's on the
                        // network again.
                        let sent = glass_core::wake::wake(&self.device, &fp);
                        let text = if sent == 0 {
                            "Couldn't send the wake-up (no network?).".to_string()
                        } else if wired {
                            format!("Sent the wake-up to {name}. It appears here when it's awake, usually within a minute. If it doesn't, Wake on LAN may be off there: on a PC, Device Manager \u{2192} its network adapter \u{2192} Power Management and Advanced (Wake on Magic Packet), and often in its BIOS too.")
                        } else {
                            format!("Sent the wake-up to {name}, but it's only known on Wi-Fi: most PCs can't wake over Wi-Fi, and a Mac needs an Apple TV or HomePod on the network to wake it. A network cable makes it reliable.")
                        };
                        self.notice = Some((text, Instant::now()));
                    } else if self.viewing.as_deref() == Some(h.as_str()) {
                        disconnect_viewer();
                    } else {
                        self.connect(h, port);
                    }
                }

                // A typed address, tucked away.
                // The link stays and toggles it (same as the Mac); Esc closes it too.
                // Off during a session (one at a time), and the box closes.
                ui.add_space(2.0);
                let live = self.session().is_some();
                if live {
                    self.show_address = false;
                }
                let link = ui.add(
                    egui::Label::new(
                        RichText::new(if self.show_address {
                            "\u{2212}  Connect by address"
                        } else {
                            "+  Connect by address"
                        })
                        .size(13.5)
                        .color(if live {
                            p.weak.gamma_multiply(0.6)
                        } else {
                            p.accent
                        }),
                    )
                    .sense(if live { Sense::hover() } else { Sense::click() }),
                );
                if !live && link.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                    self.show_address = !self.show_address;
                }
                if self.show_address && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    self.show_address = false;
                }
                if self.show_address {
                    ui.horizontal(|ui| {
                        let r = ui.add(
                            egui::TextEdit::singleline(&mut self.address)
                                .hint_text("Name or address, e.g. 192.168.1.20")
                                .margin(Margin::symmetric(10, 8))
                                .desired_width(ui.available_width() - 106.0),
                        );
                        let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        if ui
                            .add_enabled(
                                self.connecting.is_none() && self.session().is_none(),
                                accent_button("Connect", &p),
                            )
                            .clicked()
                            || enter
                        {
                            self.connect_typed();
                        }
                    });
                }
                if let Some((n, at)) = &self.notice {
                    if at.elapsed() < Duration::from_secs(10) {
                        ui.label(RichText::new(n).size(13.0).color(p.weak));
                    }
                }

                // Sharing, at the bottom.
                let space = ui.available_height() - self.share_h - 2.0;
                if space > 0.0 {
                    ui.add_space(space);
                }
                let r = card(ui, &p, |ui| self.share_card(ui, &ctx, &p));
                self.share_h = r.height();
            });

        self.dialogs(&ctx, &p);

        // GLASS_DEBUG_SHOT=FILE.bmp: save the window after 3 s and quit (checks).
        // egui's own capture: screen copies can't see an OpenGL window.
        if let Some(t) = self.shot_at {
            if t.elapsed() > Duration::from_secs(3) {
                self.shot_at = None;
                let path = std::env::var_os("GLASS_DEBUG_SHOT").unwrap_or_default();
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(
                    egui::ScreenshotCallback::new(move |img| {
                        let (w, h) = (img.size[0] as u32, img.size[1] as u32);
                        let mut b = Vec::with_capacity(54 + img.pixels.len() * 4);
                        b.extend_from_slice(b"BM");
                        b.extend_from_slice(&(54 + w * h * 4).to_le_bytes());
                        b.extend_from_slice(&[0, 0, 0, 0, 54, 0, 0, 0, 40, 0, 0, 0]);
                        b.extend_from_slice(&w.to_le_bytes());
                        b.extend_from_slice(&(-(h as i32)).to_le_bytes());
                        b.extend_from_slice(&[1, 0, 32, 0]);
                        b.extend_from_slice(&[0; 24]);
                        for p in &img.pixels {
                            b.extend_from_slice(&[p.b(), p.g(), p.r(), 255]);
                        }
                        let _ = std::fs::write(&path, b);
                        tray_send(Msg::Exit);
                    }),
                ));
            } else {
                ctx.request_repaint_after(Duration::from_millis(200));
            }
        }
    }
}

impl GlassApp {
    fn dialogs(&mut self, ctx: &egui::Context, p: &Pal) {
        let mut close = false;
        // GLASS_DEBUG_DEMO=report presses Copy itself (clipboard check).
        let auto_copy = self.demo.as_deref() == Some("report");
        match &mut self.dialog {
            Dialog::None => {}
            Dialog::Pin {
                pairing,
                host,
                port,
                pin,
                name,
            } => {
                let mut submit = None;
                modal("pin", p).show(ctx, |ui| {
                    ui.set_width(360.0);
                    ui.label(RichText::new("Enter pairing code").font(semibold(20.0)).color(p.strong));
                    ui.label(
                        RichText::new(format!("\u{201C}{name}\u{201D} is showing a 6-digit code."))
                            .color(p.text),
                    );
                    ui.add_space(8.0);
                    ui.vertical_centered(|ui| {
                        let r = ui.add(
                            egui::TextEdit::singleline(pin)
                                .hint_text("000 000")
                                .font(semibold(28.0))
                                .align(Align2::CENTER_CENTER)
                                .char_limit(7)
                                .margin(Margin::symmetric(12, 10))
                                .desired_width(220.0),
                        );
                        r.request_focus();
                    });
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("Pair only your own devices: a paired host sees what you type while you view it.")
                            .size(12.5)
                            .color(p.weak),
                    );
                    ui.add_space(8.0);
                    let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let esc = ui.input(|i| i.key_pressed(egui::Key::Escape));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.add(accent_button("Pair", p)).clicked() || enter {
                            submit = Some(true);
                        }
                        if ui.add(plain_button("Cancel", p)).clicked() || esc {
                            submit = Some(false);
                        }
                    });
                });
                if let Some(ok) = submit {
                    let digits: String = pin.chars().filter(char::is_ascii_digit).collect();
                    match (ok && !digits.is_empty(), pairing.take()) {
                        (true, Some(pr)) => {
                            let (wake, device, s, h, pt) = (
                                self.wake.clone(),
                                self.device.clone(),
                                self.settings.clone(),
                                host.clone(),
                                *port,
                            );
                            std::thread::spawn(move || {
                                connect_worker(wake, device, h, pt, Some((pr, digits)), s)
                            });
                        }
                        _ => self.connecting = None,
                    }
                    close = true;
                }
            }
            Dialog::Report(text, copied) => {
                modal("report", p).show(ctx, |ui| {
                    ui.set_width((ctx.content_rect().width() - 60.0).clamp(300.0, 720.0));
                    ui.label(
                        RichText::new("Session results")
                            .font(semibold(20.0))
                            .color(p.strong),
                    );
                    ui.label(
                        RichText::new("Copy these and paste them back to Claude.").color(p.weak),
                    );
                    ui.add_space(6.0);
                    egui::Frame::new()
                        .fill(p.track)
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(Margin::same(12))
                        .show(ui, |ui| {
                            egui::ScrollArea::both().max_height(320.0).show(ui, |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(text.as_str()).monospace().size(12.0),
                                    )
                                    .extend()
                                    .selectable(true),
                                );
                            });
                        });
                    ui.add_space(8.0);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.add(plain_button("Close", p)).clicked() {
                            close = true;
                        }
                        let label = if *copied {
                            "Copied \u{2713}"
                        } else {
                            "Copy results"
                        };
                        if ui
                            .add(accent_button(label, p).min_size(vec2(130.0, 34.0)))
                            .clicked()
                            || (auto_copy && !*copied)
                        {
                            ctx.copy_text(text.clone());
                            *copied = true;
                        }
                    });
                });
            }
            Dialog::Message(title, text) => {
                modal("msg", p).show(ctx, |ui| {
                    ui.set_width(360.0);
                    ui.label(
                        RichText::new(title.as_str())
                            .font(semibold(20.0))
                            .color(p.strong),
                    );
                    ui.label(RichText::new(text.as_str()).color(p.text));
                    ui.add_space(8.0);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.add(accent_button("OK", p)).clicked()
                            || ui.input(|i| {
                                i.key_pressed(egui::Key::Enter) || i.key_pressed(egui::Key::Escape)
                            })
                        {
                            close = true;
                        }
                    });
                });
            }
            Dialog::Settings => {
                let mut s = self.settings.clone();
                let peers: Vec<Peer> = self.device.listed_peers();
                let mut forget = None;
                let mut open_results = false;
                let mut check_updates = false;
                let mut update_now = false;
                // A page in place of the main one (Back or Esc returns), not
                // a panel over it.
                let page = ctx.content_rect();
                egui::Area::new(egui::Id::unique("settings-page"))
                    .order(egui::Order::Foreground)
                    .fixed_pos(page.min)
                    .show(ctx, |ui| {
                        egui::Frame::new()
                            .fill(p.bg)
                            .inner_margin(Margin::symmetric(24, 18))
                            .show(ui, |ui| {
                    ui.set_min_size(page.size() - egui::vec2(48.0, 36.0));
                    ui.horizontal(|ui| {
                        if ui
                            .add(egui::Button::new(
                                RichText::new("\u{2039} Back").size(14.0).color(p.text),
                            ))
                            .clicked()
                        {
                            close = true;
                        }
                        ui.add_space(12.0);
                        ui.label(RichText::new("Settings").font(semibold(20.0)).color(p.strong));
                    });
                    // The version, for checking which build this is.
                    ui.label(RichText::new(crate::banner()).size(12.5).color(p.weak));
                    ui.add_space(8.0);
                    let max_h = (page.height() - 110.0).max(240.0);
                    // A scroll bar with its own lane, not floating over the text.
                    ui.spacing_mut().scroll = egui::style::ScrollStyle::solid();
                    egui::ScrollArea::vertical().max_height(max_h).min_scrolled_height(max_h).show(ui, |ui| {
                    ui.set_width((page.width() - 64.0).min(560.0));

                    section(ui, "Appearance", p);
                    segmented(
                        ui,
                        &mut s.theme,
                        &[
                            (ThemePreference::System, "System"),
                            (ThemePreference::Light, "Light"),
                            (ThemePreference::Dark, "Dark"),
                        ],
                        p,
                    );
                    ui.add_space(10.0);

                    section(ui, "When viewing, start in", p);
                    // Radio rows, not a drop-down: a pop-up inside the panel
                    // would count as a click outside it.
                    for m in [MODE_FIT, MODE_FIT_MORE_SPACE, MODE_FIT_LARGER, MODE_HOST_SCREEN] {
                        ui.radio_value(&mut s.view, m, RichText::new(viewer::mode_name(m)).color(p.text));
                    }
                    ui.add_space(4.0);
                    section(ui, "Colour", p);
                    segmented(
                        ui,
                        &mut s.full_colour,
                        &[(false, "Fast \u{00B7} 4:2:0"), (true, "Full colour \u{00B7} 4:4:4")],
                        p,
                    );
                    ui.label(
                        RichText::new("Fast has the lowest lag. Full colour is exact but adds some lag. Either can also be switched while viewing, from the handle at the top of the viewer.")
                            .size(12.5)
                            .color(p.weak),
                    );
                    ui.add_space(10.0);

                    section(ui, "Windows shortcuts", p);
                    segmented(
                        ui,
                        &mut s.hook_shortcuts,
                        &[(false, "From the Keys menu"), (true, "Sent directly")],
                        p,
                    );
                    ui.label(
                        RichText::new("While viewing, Windows keeps a few shortcuts for itself: the Windows key, Alt+Tab, Ctrl+Esc. From the Keys menu: send them from the Keys menu in the viewer's bar. Sent directly: they go straight to the other computer while Glass is in front, using a keyboard hook, which Windows Defender may mistake for a keylogger. Changes apply from the next session.")
                            .size(12.5)
                            .color(p.weak),
                    );
                    ui.add_space(10.0);

                    section(ui, "Network", p);
                    segmented(
                        ui,
                        &mut s.anywhere,
                        &[(false, "Local network and VPN"), (true, "Anywhere")],
                        p,
                    );
                    ui.label(
                        RichText::new("Who may ask to connect when you share this PC. Local network and VPN (recommended): only addresses on home and office networks and VPNs such as Tailscale. Anywhere: also addresses from the internet, if a port is forwarded to this PC. Away from home, use a VPN such as Tailscale or WireGuard rather than forwarding a port. Everyone still has to pair first. The Glass service always takes the local network and VPNs only. Changes apply the next time sharing starts.")
                            .size(12.5)
                            .color(p.weak),
                    );
                    if super::firewall::public_open() == Some(true) {
                        ui.label(
                            RichText::new("Windows Firewall lets Glass in on public networks too (cafés, hotels). To limit it to private networks: Windows Security \u{2192} Firewall & network protection \u{2192} Allow an app through firewall \u{2192} Change settings \u{2192} Glass: untick Public. Glass doesn't change firewall settings itself.")
                                .size(12.5)
                                .color(p.warn),
                        );
                    }
                    ui.add_space(10.0);

                    section(ui, "Test sessions", p);
                    segmented(
                        ui,
                        &mut s.allow_tests,
                        &[(false, "Off"), (true, "Allow from paired devices")],
                        p,
                    );
                    ui.label(
                        RichText::new("For testing Glass between your own computers: a paired device that may view and control this PC can ask it to start a viewer session to another of your computers (or back to itself), with Glass's own settings, and read its results. It can't do anything else. A viewer window opens here while it runs. Off unless chosen.")
                            .size(12.5)
                            .color(p.weak),
                    );
                    ui.add_space(10.0);

                    section(ui, "Waking this PC", p);
                    ui.label(
                        RichText::new("Your other devices show this PC as Asleep with a Wake button when it's asleep, once they've connected to it at least once. It wakes reliably over a network cable, with Wake on LAN on: Device Manager \u{2192} Network adapters \u{2192} your Ethernet adapter \u{2192} Power Management (Allow this device to wake the computer, Only allow a magic packet) and Advanced (Wake on Magic Packet); some PCs also need it in the BIOS. Most PCs can't wake over Wi-Fi. Glass doesn't change these settings.")
                            .size(12.5)
                            .color(p.weak),
                    );
                    ui.add_space(10.0);

                    section(ui, "Clipboard", p);
                    segmented(
                        ui,
                        &mut s.clipboard,
                        &[(true, "Shared"), (false, "Off")],
                        p,
                    );
                    ui.label(
                        RichText::new("Shared: text, pictures and files copied on one computer can be pasted on the other, both ways, while a session is on. Pictures and files are sent only when you paste them. Changes apply from the next session.")
                            .size(12.5)
                            .color(p.weak),
                    );
                    ui.add_space(10.0);

                    section(ui, "Unattended access", p);
                    let svc = self.svc;
                    ui.label(
                        RichText::new(match svc {
                            super::service::State::Running if !self.svc_off => "Installed and on: the Glass service shares this PC at all times, including the lock screen, sign-in and UAC prompts. The Share this PC switch turns it off and on.",
                            super::service::State::Running | super::service::State::Stopped => "Installed, sharing off: nobody can connect until the Share this PC switch turns it on again.",
                            super::service::State::NotInstalled => "Install the Glass service to use this PC from far away: it shares at all times, including the lock screen, sign-in and UAC prompts. Windows asks for administrator rights.",
                        })
                        .size(12.5)
                        .color(p.weak),
                    );
                    let old = self.svc_out_of_date();
                    if svc != super::service::State::NotInstalled {
                        let (text, color) = match (&old, &self.svc_build) {
                            (Some(b), _) => (
                                format!("Service build {b}, but this app is {}: update the service so they match (viewers on a newer protocol are refused until then).", glass_core::BUILD),
                                p.danger,
                            ),
                            (None, Some((b, _))) => (format!("Service build {b}: up to date."), p.weak),
                            (None, None) => ("Service build: not known (installed before builds were recorded). Update it to be sure.".to_string(), p.warn),
                        };
                        ui.label(RichText::new(text).size(12.5).color(color));
                    }
                    ui.horizontal(|ui| {
                        match svc {
                            super::service::State::NotInstalled => {
                                if ui.add(accent_button("Install service \u{2026}", p)).clicked() {
                                    super::service::run_elevated("install");
                                }
                            }
                            _ => {
                                let update = if old.is_some() || self.svc_build.is_none() {
                                    ui.add(accent_button("Update service \u{2026}", p))
                                } else {
                                    ui.add(plain_button("Update to this build \u{2026}", p))
                                };
                                if update.clicked() {
                                    super::service::run_elevated("install");
                                }
                                if ui.add(plain_button("Remove service \u{2026}", p)).clicked() {
                                    super::service::run_elevated("uninstall");
                                }
                            }
                        }
                    });
                    ui.add_space(10.0);

                    section(ui, "Virtual display", p);
                    ui.label(
                        RichText::new(if self.vdisp {
                            "Installed: a screen that only Glass uses, so a viewer can see this PC at its own size and refresh, with sharp text and no black bars (being finished: for now it shows as a second screen in Windows' Display settings)."
                        } else if super::vdisplay::bundled() {
                            "Lets a viewer see this PC at its own size and refresh (for example a MacBook's 2940\u{00D7}1912), with sharp text and no black bars. Installs the open-source Virtual Display Driver once; Windows asks for administrator rights, and may ask whether to trust its publisher, SignPath Foundation."
                        } else {
                            "Not in this build of Glass (the vdd folder is missing)."
                        })
                        .size(12.5)
                        .color(p.weak),
                    );
                    ui.horizontal(|ui| {
                        if self.vdisp {
                            if ui.add(plain_button("Remove virtual display \u{2026}", p)).clicked() {
                                super::vdisplay::run_elevated("uninstall");
                            }
                        } else if super::vdisplay::bundled()
                            && ui.add(accent_button("Install virtual display \u{2026}", p)).clicked()
                        {
                            super::vdisplay::run_elevated("install");
                        }
                    });
                    ui.add_space(10.0);

                    section(ui, "Updates", p);
                    let (text, colour) = match &self.upd {
                        Upd::Idle => (format!("This is {}. Glass never updates by itself: check, then choose.", glass_core::BUILD), p.weak),
                        Upd::Busy(what) => (what.clone(), p.text),
                        Upd::Newer(n) => (format!("{} is available (this is {}).", n.tag, glass_core::BUILD), p.text),
                        Upd::Newest => (format!("{} is the newest build.", glass_core::BUILD), p.weak),
                        Upd::Failed(e) => (format!("Not updated: {e}"), p.warn),
                    };
                    ui.label(RichText::new(text).size(12.5).color(colour));
                    let busy = matches!(self.upd, Upd::Busy(_));
                    ui.horizontal(|ui| {
                        if ui.add_enabled(!busy, plain_button("Check for updates", p)).clicked() {
                            check_updates = true;
                        }
                        if let Upd::Newer(n) = &self.upd {
                            let label = if matches!(self.svc, super::service::State::NotInstalled) {
                                format!("Update now to {}", n.tag)
                            } else {
                                format!("Update now to {} \u{2026}", n.tag)
                            };
                            if ui.add(accent_button(&label, p)).clicked() {
                                update_now = true;
                            }
                        }
                    });
                    ui.add_space(10.0);

                    section(ui, "Session results", p);
                    ui.label(
                        RichText::new("Numbers from the last session (also saved next to Glass.exe, and by the service in C:\\ProgramData\\Glass\\agent-results.txt).")
                            .size(12.5)
                            .color(p.weak),
                    );
                    if ui.add(plain_button("Last session\u{2019}s results \u{2026}", p)).clicked() {
                        open_results = true;
                    }
                    ui.add_space(10.0);

                    section(ui, "Paired devices", p);
                    if peers.is_empty() {
                        ui.label(RichText::new("None yet.").color(p.weak));
                    }
                    for peer in &peers {
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 0.0;
                                ui.label(RichText::new(truncate(&peer.name, 32)).color(p.strong));
                                // The id tells apart two with one name (an
                                // old identity from an earlier install).
                                let id = format!(
                                    "id {}",
                                    glass_core::identity::fingerprint_short(&peer.fingerprint)
                                );
                                let mut roles = Vec::new();
                                if peer.roles & ROLE_VIEWER != 0 {
                                    roles.push("can view this PC");
                                }
                                if peer.roles & ROLE_HOST != 0 {
                                    roles.push("this PC can view it");
                                }
                                roles.push(&id);
                                ui.label(RichText::new(roles.join(" \u{00B7} ")).size(12.5).color(p.weak));
                            });
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let f = ui.add(
                                    egui::Label::new(RichText::new("Forget").color(p.danger)).sense(Sense::click()),
                                );
                                if f.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                                    forget = Some(peer.fingerprint);
                                }
                            });
                        });
                    }
                    ui.add_space(10.0);
                    ui.label(
                        RichText::new(format!(
                            "This PC \u{201C}{}\u{201D} \u{00B7} id {} \u{00B7} protocol v{}",
                            self.device.name,
                            fingerprint_short(&self.device.fingerprint()),
                            PROTOCOL_VERSION
                        ))
                        .size(12.0)
                        .color(p.weak),
                    );
                    });
                            });
                    });
                if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                    close = true;
                }
                if s != self.settings {
                    if s.theme != self.settings.theme {
                        ctx.set_theme(s.theme);
                    }
                    if s.clipboard != self.settings.clipboard {
                        super::service::set_clipboard(s.clipboard);
                    }
                    if s.allow_tests != self.settings.allow_tests {
                        super::service::set_tests(s.allow_tests);
                    }
                    self.settings = s;
                    self.settings.save();
                }
                if let Some(fp) = forget {
                    let _ = self.device.forget(&fp);
                    self.scan();
                }
                if open_results {
                    self.dialog = Dialog::Report(self.results_text(), false);
                    return;
                }
                if check_updates {
                    self.check_updates();
                }
                if update_now {
                    self.update_now();
                }
            }
        }
        if close {
            self.dialog = Dialog::None;
        }
    }
}

/// Ends the session being viewed: closes the viewer window (as its own
/// Disconnect does); the worker then reports the results.
fn disconnect_viewer() {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW, WM_CLOSE};
    unsafe {
        if let Ok(h) = FindWindowW(windows::core::w!("GlassViewer"), None) {
            let _ = PostMessageW(Some(h), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

/// The app window's handle (eframe's, through raw-window-handle).
fn frame_hwnd(frame: &eframe::Frame) -> Option<windows::Win32::Foundation::HWND> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match frame.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(windows::Win32::Foundation::HWND(h.hwnd.get() as *mut _)),
        _ => None,
    }
}

/// Whether the title bar should be dark for `theme`.
fn title_dark(theme: ThemePreference, ctx: &egui::Context) -> bool {
    match theme {
        ThemePreference::Dark => true,
        ThemePreference::Light => false,
        ThemePreference::System => ctx.global_style().visuals.dark_mode,
    }
}

/// A dark or light title bar, redrawn now. Setting the attribute alone
/// left the bar light on screen (m5-test94, started by a double-click):
/// Windows redraws the caption when the window's active state is re-sent,
/// so that is done here too.
fn set_title_dark(hwnd: windows::Win32::Foundation::HWND, dark: bool) {
    use windows::core::BOOL;
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, IsWindowVisible, SendMessageW, SetWindowPos, SWP_FRAMECHANGED,
        SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, WM_NCACTIVATE,
    };
    let v = BOOL::from(dark);
    TITLE_DARK.store(
        if dark { 2 } else { 1 },
        std::sync::atomic::Ordering::Relaxed,
    );
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &v as *const BOOL as *const _,
            std::mem::size_of::<BOOL>() as u32,
        );
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
        if IsWindowVisible(hwnd).as_bool() {
            let active = GetForegroundWindow() == hwnd;
            let _ = SendMessageW(
                hwnd,
                WM_NCACTIVATE,
                Some(WPARAM(usize::from(!active))),
                Some(LPARAM(0)),
            );
            let _ = SendMessageW(
                hwnd,
                WM_NCACTIVATE,
                Some(WPARAM(usize::from(active))),
                Some(LPARAM(0)),
            );
        }
    }
}

/// The title bar colour last set (`set_title_dark`): 0 none yet, 1 light,
/// 2 dark.
static TITLE_DARK: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// winit sets the title bar from Windows' own app theme whenever Windows
/// broadcasts a settings change (it ignores a theme set later): light on a
/// PC whose apps are light, over Glass's dark, until something set it again
/// (8 Dec, after a restore from the taskbar). Glass's colour goes back on
/// straight after winit's.
fn keep_title_colour(hwnd: windows::Win32::Foundation::HWND) {
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
    use windows::Win32::UI::WindowsAndMessaging::{WM_SETTINGCHANGE, WM_THEMECHANGED};
    unsafe extern "system" fn proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _id: usize,
        _data: usize,
    ) -> LRESULT {
        let r = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
        if msg == WM_SETTINGCHANGE || msg == WM_THEMECHANGED {
            match TITLE_DARK.load(std::sync::atomic::Ordering::Relaxed) {
                1 => set_title_dark(hwnd, false),
                2 => set_title_dark(hwnd, true),
                _ => {}
            }
        }
        r
    }
    unsafe {
        let _ = SetWindowSubclass(hwnd, Some(proc), 1, 0);
    }
}

/// Starts an elevated copy of Glass (Windows asks). True if it started.
fn restart_elevated(share: bool) -> bool {
    use windows::core::{w, PCWSTR};
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let e: Vec<u16> = exe
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let r = unsafe {
        ShellExecuteW(
            None,
            w!("runas"),
            PCWSTR(e.as_ptr()),
            // `--restarted`: this window is closing, so the new one waits
            // for it rather than handing over to it (`first_instance`).
            if share {
                w!("--share --restarted")
            } else {
                w!("--restarted")
            },
            None,
            SW_SHOWNORMAL,
        )
    };
    r.0 as isize > 32
}
