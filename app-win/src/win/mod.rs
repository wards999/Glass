//! Windows-only pieces. Host: D3D11 device, Windows.Graphics.Capture, NVENC,
//! input injection. Viewer (`viewer.rs`): D3D11VA decode, flip-model present.

pub mod app;
mod bar;
mod blocker;
mod broker;
pub mod browse;
mod capture;
mod clip;
mod cuda;
mod cursor;
mod d3d;
mod dda;
mod decode;
mod decode444;
pub mod desktop;
mod display;
pub mod dpapi;
mod encode;
mod firewall;
mod gpuclock;
mod helper;
mod inject;
mod mdns;
mod netif;
mod notice;
mod nvenc;
#[allow(
    non_upper_case_globals,
    non_camel_case_types,
    non_snake_case,
    dead_code,
    unused_imports,
    clippy::all
)]
mod nvenc_sys;
mod photos;
mod pipe;
mod play;
mod present;
mod sas;
mod scale;
mod scene;
pub mod service;
mod slog;
mod sound;
mod stats_box;
pub mod update;
pub mod vdisplay;
mod vfiles;
pub mod viewer;
mod vscreen;
pub mod wlan;

use glass_core::clock;
use glass_core::identity::fingerprint_short;
use glass_core::input::InputAction;
use glass_core::net::{HostEvent, HostListener, HostOptions, HostSession};
use glass_core::packet::OutFrame;
use glass_core::protocol::{CursorShape, StreamInfo, DEFAULT_PORT, FLAG_IDR};
use glass_core::recording::{
    FrameMeta, RecordingHeader, RecordingWriter, CHROMA_420, CHROMA_444, CODEC_HEVC,
};
use glass_core::stats::{IntervalTracker, StatRing, Summary};
use std::error::Error;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;

pub type Res<T> = Result<T, Box<dyn Error>>;

pub fn list() -> Res<()> {
    d3d::init_process();
    println!("Monitors:");
    for (i, m) in capture::monitors()?.iter().enumerate() {
        println!(
            "  [{i}] {} {}x{} @ {} Hz{}",
            m.name,
            m.width,
            m.height,
            m.refresh_hz,
            if m.primary { " (primary)" } else { "" }
        );
    }
    println!("GPUs:");
    for a in d3d::adapters()? {
        println!("  {} (vendor {:04x})", a.name, a.vendor_id);
    }
    Ok(())
}

pub(crate) struct Args {
    pub(crate) monitor: usize,
    pub(crate) seconds: f64,
    pub(crate) chroma444: bool,
    pub(crate) mbps: u32,
    pub(crate) port: u16,
    pub(crate) log: Option<String>,
    /// Listen on 127.0.0.1 only (local tests; no firewall prompt).
    pub(crate) local: bool,
    /// Ask on the console before each (paired) viewer connects.
    pub(crate) ask: bool,
    /// A fixed pairing PIN (tests and local checks only).
    pub(crate) pin: Option<String>,
    /// The service's agent: Desktop Duplication following the lock screen
    /// and UAC prompts, input on whichever desktop is showing (M3f).
    pub(crate) desktops: bool,
    /// Switch this screen to the mode that best fits the viewer while it's
    /// connected (`--keep-resolution` turns it off).
    pub(crate) match_res: bool,
    /// Share the clipboard with the viewer (M5c; `--no-clipboard` turns it off).
    pub(crate) clipboard: bool,
    /// Accept viewers from any address (`--anywhere`); by default only the
    /// local network and VPNs (M6b).
    pub(crate) anywhere: bool,
    /// Use the virtual display when viewed (`--no-virtual-display` turns it
    /// off: the viewer gets this PC's own screen; 2026-12-01, to compare a
    /// game's smoothness with and without it).
    pub(crate) virtual_display: bool,
    /// The virtual display at twice the viewer's refresh (the default since
    /// m5-test87: smoother from the Mac, user-checked; `--vd-viewer-refresh`
    /// turns it off; `vscreen::DOUBLE_REFRESH`).
    pub(crate) vd_double: bool,
    /// The service's pipes to its helpers (ADR 0017): their name prefix.
    pub(crate) pipes: String,
    pub(crate) out: String,
}

pub(crate) fn parse(args: &[String]) -> Res<Args> {
    let mut a = Args {
        monitor: 0,
        seconds: 10.0,
        chroma444: false,
        mbps: 80,
        port: DEFAULT_PORT,
        log: None,
        local: false,
        ask: false,
        pin: None,
        desktops: false,
        match_res: true,
        clipboard: true,
        anywhere: false,
        virtual_display: true,
        vd_double: true,
        pipes: "Glass".to_string(),
        out: String::new(),
    };
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut val = || it.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--monitor" => a.monitor = val()?.parse()?,
            "--seconds" => a.seconds = val()?.parse()?,
            "--mbps" => a.mbps = val()?.parse()?,
            "--port" => a.port = val()?.parse()?,
            "--log" => a.log = Some(val()?.to_string()),
            "--local" => a.local = true,
            "--ask" => a.ask = true,
            "--pin" => a.pin = Some(val()?.to_string()),
            "--desktops" => a.desktops = true,
            "--keep-resolution" => a.match_res = false,
            "--no-clipboard" => a.clipboard = false,
            "--anywhere" => a.anywhere = true,
            "--no-virtual-display" => a.virtual_display = false,
            "--vd-double-refresh" => a.vd_double = true,
            "--vd-viewer-refresh" => a.vd_double = false,
            "--pipes" => a.pipes = val()?.to_string(),
            "--chroma" => {
                a.chroma444 = match val()?.as_str() {
                    "444" => true,
                    "420" => false,
                    v => return Err(format!("--chroma must be 420 or 444, got {v}").into()),
                }
            }
            s if !s.starts_with("--") && a.out.is_empty() => a.out = s.to_string(),
            s => return Err(format!("unknown argument {s}").into()),
        }
    }
    Ok(a)
}

fn ms(us: u32) -> f64 {
    us as f64 / 1000.0
}

pub fn fmt_line(name: &str, s: &Summary) -> String {
    format!(
        "  {name:<18} p50 {:>7.2} ms  p99 {:>7.2} ms  max {:>7.2} ms  sd {:>6.2} ms  (n={})",
        ms(s.p50_us),
        ms(s.p99_us),
        ms(s.max_us),
        s.stddev_us / 1000.0,
        s.count
    )
}

fn line(name: &str, s: &Summary) {
    println!("{}", fmt_line(name, s));
}

fn size_line(s: &Summary) -> String {
    format!(
        "  frame size         p50 {:>6.1} KB  p99 {:>6.1} KB  max {:>6.1} KB",
        s.p50_us as f64 / 1e3,
        s.p99_us as f64 / 1e3,
        s.max_us as f64 / 1e3
    )
}

pub fn record(args: &[String]) -> Res<()> {
    let a = parse(args)?;
    if a.out.is_empty() {
        return Err("missing output path".into());
    }
    d3d::init_process();
    let monitors = capture::monitors()?;
    let mon = monitors
        .get(a.monitor)
        .ok_or_else(|| format!("no monitor {} (see `glass list`)", a.monitor))?;
    let gpu = d3d::Gpu::new_nvidia()?;
    println!(
        "Recording monitor [{}] {} {}x{} @ {} Hz on {} | HEVC {} {} Mbps | {} s",
        a.monitor,
        mon.name,
        mon.width,
        mon.height,
        mon.refresh_hz,
        gpu.name,
        if a.chroma444 { "4:4:4" } else { "4:2:0" },
        a.mbps,
        a.seconds
    );

    let mut cap = capture::Capture::start(&gpu, mon, false)?;
    let (w, h) = cap.size();
    let mut enc = encode::Encoder::new(
        &gpu.device,
        &encode::Config {
            width: w,
            height: h,
            fps: mon.refresh_hz,
            bitrate: a.mbps as i64 * 1_000_000,
            chroma444: a.chroma444,
            keep_last: false,
        },
    )?;

    // Preallocate the whole recording so the loop does no I/O or reallocation.
    let est = (a.seconds * a.mbps as f64 * 1e6 / 8.0 * 2.0) as usize + (64 << 20);
    let header = RecordingHeader {
        codec: CODEC_HEVC,
        chroma: if a.chroma444 { CHROMA_444 } else { CHROMA_420 },
        width: w,
        height: h,
        fps: mon.refresh_hz,
    };
    let mut writer = RecordingWriter::new(Vec::with_capacity(est), &header)?;

    let mut encode_ring = StatRing::new(); // frame arrival -> packet out
    let mut lead_ring = StatRing::new(); // frame arrival -> compositor (present-target) timestamp
    let mut size_ring = StatRing::new(); // bytes per frame
    let mut intervals = IntervalTracker::default(); // between captured frames
    let mut frame_id = 0u32;
    let mut skipped = 0u32;
    let mut idr_bytes = 0usize;
    let mut total_bytes = 0u64;

    let t0 = clock::now_us();
    let end = t0 + (a.seconds * 1e6) as u64;
    while clock::now_us() < end {
        cap.wait(50);
        while let Some(frame) = cap.next_frame()? {
            let arrival = clock::now_us();
            if frame.size != (w, h) {
                skipped += 1; // LATER(M7): handle resolution changes.
                continue;
            }
            // SystemRelativeTime turns out to be the *target present* time and
            // is usually ahead of arrival, so the arrival time is the capture
            // timestamp; the compositor time is kept only for pacing stats.
            lead_ring.push((frame.ts_us as i64 - arrival as i64).max(0) as u32);
            intervals.tick(frame.ts_us);
            let force_idr = frame_id == 0;
            let mut wrote: Res<()> = Ok(());
            enc.encode(
                &frame.texture,
                arrival as i64,
                force_idr,
                |data, key, pts| {
                    let out = clock::now_us();
                    let encode_us = out.saturating_sub(arrival) as u32;
                    encode_ring.push(encode_us);
                    size_ring.push(data.len() as u32);
                    total_bytes += data.len() as u64;
                    if key && idr_bytes == 0 {
                        idr_bytes = data.len();
                    }
                    let meta = FrameMeta {
                        frame_id,
                        flags: if key { FLAG_IDR } else { 0 },
                        capture_ts_us: pts as u64,
                        encode_us,
                        len: data.len() as u32,
                    };
                    if let Err(e) = writer.write_frame(&meta, data) {
                        wrote = Err(e.into());
                    }
                },
            )?;
            wrote?;
            frame_id += 1;
        }
    }
    enc.flush(|data, key, pts| {
        let meta = FrameMeta {
            frame_id,
            flags: if key { FLAG_IDR } else { 0 },
            capture_ts_us: pts as u64,
            encode_us: 0,
            len: data.len() as u32,
        };
        let _ = writer.write_frame(&meta, data);
    })?;
    let elapsed = (clock::now_us() - t0) as f64 / 1e6;
    let buf = writer.into_inner();
    std::fs::write(&a.out, &buf)?;

    println!(
        "Wrote {} ({:.1} MB): {} frames in {:.1} s ({:.1} fps captured), {} skipped",
        a.out,
        buf.len() as f64 / 1e6,
        frame_id,
        elapsed,
        frame_id as f64 / elapsed,
        skipped
    );
    println!(
        "  bitrate {:.1} Mbps avg | first IDR {:.0} KB",
        total_bytes as f64 * 8.0 / elapsed / 1e6,
        idr_bytes as f64 / 1e3
    );
    line("encode", &encode_ring.summary());
    line("WGC ts lead", &lead_ring.summary());
    line("capture interval", &intervals.intervals.summary());
    println!("{}", size_line(&size_ring.summary()));
    Ok(())
}

/// 1 ms timer resolution while it lives (then back to the default).
struct FineTimer;

impl FineTimer {
    fn new() -> Self {
        // SAFETY: a plain winmm call, undone in Drop.
        unsafe { windows::Win32::Media::timeBeginPeriod(1) };
        Self
    }
}

impl Drop for FineTimer {
    fn drop(&mut self) {
        // SAFETY: matches the timeBeginPeriod in `new`.
        unsafe { windows::Win32::Media::timeEndPeriod(1) };
    }
}

/// Still-picture refinement: this long after the last change (m5-test25:
/// 200 ms sent 122 quality keyframes in 3.5 minutes of scrolling, ~430 KB
/// each across QUIETPC's eero mesh hop; input -> screen went from ~35 to
/// 49 ms p50; 400 ms in m5-test27 felt slow to sharpen; 300 ms in
/// m5-test29 sharpened in ~0.5 s; 200 ms once the quality frame was a
/// correction; 100 ms for SPEC's 150 ms, then 60: the scorecard's timeline
/// showed sharp frames made at +101-118 ms, shown at 128-189 ms)...
const REFINE_AFTER_US: u64 = 60_000;
/// ...and this long after the last typing key (`InputAction::is_typing`;
/// clicks, scrolls and navigation keys don't hold it): while someone types, each keystroke's frame mustn't
/// wait behind a big one (m5-test40's scorecard: at 100 ms, input every
/// 100 ms let quality frames in between; the Mac's p99 rose to 147-279 ms)...
const REFINE_AFTER_INPUT_US: u64 = 300_000;
/// A frame that comes after the screen was still this long starts a new
/// picture (a photo opening, a page loading, a window switching): it goes at
/// the quality frame's QP at once, sharp with no blur first, as other tools
/// do (StarDesk: "crystal clear immediately"). Frames closer together
/// (scrolling, animation) keep the budget; m5-test27's floor on every frame
/// made scrolling stall.
const FIRST_SHARP_AFTER_US: u64 = 250_000;
/// ...after changes worth it (bytes of real changes since the last one: a
/// clock ticking or a caret blinking doesn't earn one)...
const REFINE_MIN_CHANGE: usize = 100_000;
/// ...or one frame this big (m5-test135): on a busy link a detailed photo's
/// first frame came coarse (27 dB) and under the total, and was never
/// sharpened; QUIETPC's photo test at 10 KB: 6/6 sharp.
const REFINE_BIG_FRAME: usize = 10_000;
/// A new picture's own frame sharp: within this long of the first change
/// after a still spell, the first frame of [`SHARP_BIG_FRAME`] or more gets
/// its quality frame right behind it (`TUNE_SHARP_BIG_KB`; default since
/// m5-test138). QUIETPC, JPEGView: the photo coarse for 104-134 ms before,
/// 48-60 ms with it; scrolling unchanged (13.3 / 13.4 late per 1000).
const SHARP_BIG_WINDOW_US: u64 = 200_000;
const SHARP_BIG_FRAME: usize = 10_000;
/// "Still, then a new picture": changes under this many thousandths of
/// the screen, or in the taskbar, don't break the stillness
/// (`TUNE_STILL_AREA`). m5-test149 on QUIETPC: photos sharp at once with
/// tray meters running (off: soft, sharp 51 ms later); browser unchanged.
const STILL_AREA_PERMILLE: u32 = 5;
/// The `TUNE_VIDEO_WAIT_MS` trial: this many frames within
/// [`MOTION_WINDOW_US`] of the last change is steady motion (a video).
const MOTION_FRAMES: usize = 8;
const MOTION_WINDOW_US: u64 = 500_000;
/// ...one high-quality keyframe of the last picture (m5-test22: three
/// passes at the normal per-frame budget never sharpened photos)...
const REFINE_PASSES: u32 = 1;
/// ...and at most one this often (2 s in m5-test27: flicking to the next
/// photo within 2 s of the last waited the rest of the 2 s to sharpen).
const REFINE_EVERY_US: u64 = 500_000;

/// The encoder's bitrate for a viewer's limit: coarse steps (each change
/// costs a keyframe with FFmpeg's NVENC), the largest at or under the limit,
/// never above ours.
const BITRATE_STEPS: [i64; 8] = [80, 60, 40, 30, 20, 15, 10, 8];

fn bitrate_step(limit: i64, ours: i64) -> i64 {
    BITRATE_STEPS
        .iter()
        .map(|m| m * 1_000_000)
        .find(|&b| b <= limit && b <= ours)
        .unwrap_or(8_000_000)
        .min(ours)
}

/// The next bitrate step above `cur` (bits/s), never above ours.
fn step_up(cur: i64, ours: i64) -> i64 {
    BITRATE_STEPS
        .iter()
        .rev()
        .map(|m| m * 1_000_000)
        .find(|&b| b > cur)
        .unwrap_or(ours)
        .min(ours)
}

/// The results' word for `qos::QOS_*`.
pub(crate) fn qos_word(q: u32) -> &'static str {
    match q as u8 {
        glass_core::qos::QOS_MARKED => "yes",
        glass_core::qos::QOS_REFUSED => "no (refused by Windows)",
        _ => "not yet",
    }
}

/// This PC's LAN address: an Ethernet or Wi-Fi adapter's (not a VPN's or
/// a virtual switch's, `netif`), else the one the OS would route through
/// (no packet is sent).
fn lan_ip() -> Option<std::net::IpAddr> {
    if let Some(v4) = netif::lan_ipv4() {
        return Some(std::net::IpAddr::V4(v4));
    }
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?; // TEST-NET-1: only used to pick a route
    s.local_addr().ok().map(|a| a.ip())
}

/// Per-session host counters and timing rings.
struct HostRun {
    frame_id: u32,
    /// Where this session part's frame numbers started.
    first_frame_id: u32,
    /// The next frame recovers the viewer from a loss (v20).
    recovery_next: bool,
    /// Losses recovered without a keyframe, and ones that needed one.
    rfi_recoveries: u32,
    rfi_keyframes: u32,
    encode: StatRing, // capture arrival -> encoded packet out
    /// The same, by colour (the current one in `chroma444`), and for the
    /// still-picture quality frames alone: which of them keeps up with
    /// motion (m5-test30: card animations missing in 4:4:4 only).
    encode_444: StatRing,
    encode_420: StatRing,
    /// The encode split (direct NVENC): before the encoder (scaling, copies
    /// queued), waiting for the GPU to finish them, NVENC itself.
    enc_before: StatRing,
    enc_gpu: StatRing,
    enc_nvenc: StatRing,
    /// The GPU's clocks and power state, sampled off the encode path.
    gpu: Option<gpuclock::Sampler>,
    refine_encode: StatRing,
    chroma444: bool,
    send: StatRing, // packetise + send_to for one frame
    size: StatRing, // bytes per frame
    /// Where the screen changed (m5-test145).
    changes: glass_core::screenchange::ChangeStats,
    intervals: IntervalTracker,
    idrs: u32,
    idle_idrs: u32,
    /// Still-picture refinement passes sent, and their bytes.
    refines: u32,
    /// New pictures (the first frame after stillness) sent sharp at once.
    first_sharp: u32,
    /// Each encoder started this session: which, in which colour.
    encoder: String,
    refine_bytes: u64,
    /// What blocked input during the session, and for how long (Âµs).
    blocked_by: Vec<String>,
    blocked_us: u64,
    not_sent: u32,
    skipped: u32,
    /// Started again at the capture's new size (m5-test74/76), and the
    /// last frame of another size.
    recaptures: u32,
    wrong_size: (u32, u32),
    /// What Windows said the screen's size was then (diagnosis, m5-test80).
    wrong_shown: Option<(u32, u32)>,
    /// Frames the frame-rate cap didn't send (a newer one went instead),
    /// and the rate it sends at.
    capped: u32,
    send_hz: u32,
    /// Encode time, a running average (µs), and how often the encoder's
    /// load lowered the frame rate, and to what.
    enc_avg_us: f64,
    /// Encoding a still picture's quality frame (not counted in the average:
    /// it's slow on purpose, and the screen is still).
    in_quality: bool,
    load_lowered: u32,
    load_lowest_hz: u32,
    /// Worst moments (M5): the longest pauses in capture while the picture
    /// was moving (Âµs into the session, gap), and the biggest frames (Âµs,
    /// bytes, encode Âµs, keyframe). Longest / biggest first.
    /// Rate control (M5): the encoder's bitrate now, the lowest set, and
    /// how many changes (0 = none yet: our own setting).
    rate_now: i64,
    rate_lo: i64,
    rate_changes: u32,
    /// The frame-rate lever: the full rate, how often it changed, and how
    /// often it went down to the viewer's refresh; the video rate (bits/s,
    /// smoothed) and when the last frame went.
    full_hz: u32,
    send_1x: bool,
    fps_changes: u32,
    fps_lowered: u32,
    avg_bps: f64,
    last_out_us: u64,
    t0: u64,
    last_capture: u64,
    /// When Windows drew the last frame picked up (its own time, µs).
    last_drawn: u64,
    last_gap: u64,
    /// Pauses: when, the gap in picking frames up, and the gap in Windows
    /// drawing them (m5-test83: which side paused).
    pauses: Vec<(u64, u64, u64)>,
    big: Vec<(u64, usize, u32, bool)>,
    error: Option<String>,
    /// This PC's Wi-Fi link during the session (M4 step 5).
    wifi: wlan::WifiWatch,
}

impl HostRun {
    /// A pause in capture after frames were coming steadily (a game
    /// freezing, capture stalling), not a still screen.
    fn note_capture(&mut self, now: u64, drawn: u64) {
        if self.last_capture > 0 {
            let gap = now.saturating_sub(self.last_capture);
            let drawn_gap = drawn.saturating_sub(self.last_drawn);
            let moving = self.last_gap < 30_000;
            if moving && gap > 40_000 && now > self.t0 + 2_000_000 {
                let at = now.saturating_sub(self.t0);
                if self.pauses.len() < 5 || gap > self.pauses.last().map_or(0, |p| p.1) {
                    self.pauses.push((at, gap, drawn_gap));
                    self.pauses.sort_by_key(|p| std::cmp::Reverse(p.1));
                    self.pauses.truncate(5);
                }
            }
            self.last_gap = gap;
        }
        self.last_capture = now;
        self.last_drawn = drawn;
    }

    /// "worst moments (M5): â€¦", for the results.
    fn moments_line(&self) -> Option<String> {
        let when = |us: u64| {
            let s = us as f64 / 1e6;
            format!("{}:{:04.1}", (s / 60.0) as u64, s % 60.0)
        };
        let mut parts = Vec::new();
        if !self.pauses.is_empty() {
            let p: Vec<String> = self
                .pauses
                .iter()
                .map(|(at, gap, drawn)| {
                    format!(
                        "{} {:.0} ms (Windows drew none for {:.0})",
                        when(*at),
                        *gap as f64 / 1e3,
                        *drawn as f64 / 1e3
                    )
                })
                .collect();
            // Windows drew none for about as long: it (or the game, or the
            // virtual display) paused. Much less: frames were drawn but
            // Glass picked them up late.
            parts.push(format!("capture paused while moving: {}", p.join(", ")));
        }
        if !self.big.is_empty() {
            let b: Vec<String> = self
                .big
                .iter()
                .map(|(at, bytes, enc, key)| {
                    format!(
                        "{} {:.0} KB in {:.1} ms{}",
                        when(*at),
                        *bytes as f64 / 1e3,
                        *enc as f64 / 1e3,
                        if *key { " (keyframe)" } else { "" }
                    )
                })
                .collect();
            parts.push(format!("biggest frames: {}", b.join(", ")));
        }
        (!parts.is_empty()).then(|| {
            format!(
                "  worst moments (M5, time into the session): {}",
                parts.join(" | ")
            )
        })
    }

    fn new() -> Self {
        Self {
            wifi: wlan::WifiWatch::start(),
            frame_id: 0,
            first_frame_id: 0,
            recovery_next: false,
            rfi_recoveries: 0,
            rfi_keyframes: 0,
            encode: StatRing::new(),
            encode_444: StatRing::new(),
            encode_420: StatRing::new(),
            enc_before: StatRing::new(),
            enc_gpu: StatRing::new(),
            enc_nvenc: StatRing::new(),
            gpu: gpuclock::Sampler::start(),
            refine_encode: StatRing::new(),
            chroma444: false,
            send: StatRing::new(),
            size: StatRing::new(),
            changes: Default::default(),
            intervals: IntervalTracker::default(),
            idrs: 0,
            idle_idrs: 0,
            refines: 0,
            first_sharp: 0,
            encoder: String::new(),
            refine_bytes: 0,
            blocked_by: Vec::new(),
            blocked_us: 0,
            not_sent: 0,
            skipped: 0,
            recaptures: 0,
            wrong_size: (0, 0),
            wrong_shown: None,
            capped: 0,
            send_hz: 0,
            enc_avg_us: 0.0,
            in_quality: false,
            load_lowered: 0,
            load_lowest_hz: 0,
            rate_now: 0,
            rate_lo: 0,
            rate_changes: 0,
            full_hz: 0,
            send_1x: false,
            fps_changes: 0,
            fps_lowered: 0,
            avg_bps: 0.0,
            last_out_us: 0,
            t0: clock::now_us(),
            last_capture: 0,
            last_drawn: 0,
            last_gap: u64::MAX,
            pauses: Vec::with_capacity(8),
            big: Vec::with_capacity(8),
            error: None,
        }
    }

    /// Encoder output -> network. Called from inside the encode callback.
    /// `input_seq`: input applied when the frame was captured.
    fn on_packet<V: ViewerLink>(
        &mut self,
        session: &mut V,
        capture_us: u64,
        input_seq: u32,
        data: &[u8],
        key: bool,
    ) {
        let out = clock::now_us();
        let encode_us = out.saturating_sub(capture_us) as u32;
        // The first frame after a reference invalidation recovers the
        // viewer from its loss (v20).
        let recovery = !key && std::mem::take(&mut self.recovery_next);
        let f = OutFrame {
            frame_id: self.frame_id,
            flags: if key { FLAG_IDR } else { 0 }
                | if recovery {
                    glass_core::protocol::FLAG_RECOVERY
                } else {
                    0
                },
            capture_ts_us: capture_us,
            encode_us,
            input_seq,
        };
        self.frame_id = self.frame_id.wrapping_add(1);
        match session.send_frame(&f, data) {
            Ok(true) => {
                if self.last_out_us > 0 {
                    let dt = out.saturating_sub(self.last_out_us).clamp(1_000, 1_000_000) as f64;
                    let inst = data.len() as f64 * 8.0 * 1e6 / dt;
                    self.avg_bps += (inst - self.avg_bps) * 0.05;
                }
                self.last_out_us = out;
                let at = out.saturating_sub(self.t0);
                if self.big.len() < 5 || data.len() > self.big.last().map_or(0, |b| b.1) {
                    self.big.push((at, data.len(), encode_us, key));
                    self.big.sort_by_key(|b| std::cmp::Reverse(b.1));
                    self.big.truncate(5);
                }
                self.encode.push(encode_us);
                if !self.in_quality {
                    self.enc_avg_us += (encode_us as f64 - self.enc_avg_us) * 0.05;
                }
                if self.chroma444 {
                    self.encode_444.push(encode_us);
                } else {
                    self.encode_420.push(encode_us);
                }
                self.send.push(clock::now_us().saturating_sub(out) as u32);
                self.size.push(data.len() as u32);
                self.idrs += key as u32;
            }
            Ok(false) => self.not_sent += 1,
            Err(e) => self.error = Some(format!("send failed: {e}")),
        }
    }
}

/// `glass host`: waits for a viewer, streams the monitor live until it leaves,
/// prints the session's numbers, and waits for the next viewer.
/// Clicking inside a console with QuickEdit on starts a selection, and Windows
/// then pauses the process at its next console write (freezing the host).
fn disable_quick_edit() {
    use windows::Win32::System::Console::{
        GetConsoleMode, GetStdHandle, SetConsoleMode, CONSOLE_MODE, ENABLE_EXTENDED_FLAGS,
        ENABLE_QUICK_EDIT_MODE, STD_INPUT_HANDLE,
    };
    unsafe {
        let Ok(h) = GetStdHandle(STD_INPUT_HANDLE) else {
            return;
        };
        let mut mode = CONSOLE_MODE(0);
        if GetConsoleMode(h, &mut mode).is_ok() {
            let _ = SetConsoleMode(h, (mode & !ENABLE_QUICK_EDIT_MODE) | ENABLE_EXTENDED_FLAGS);
        }
    }
}

pub fn host(args: &[String]) -> Res<()> {
    host_with(
        args,
        HostUi {
            event: Box::new(crate::print_event),
            line: Box::new(|l| println!("{l}")),
            report: Box::new(|_| {}),
            stop: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            end: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        },
    )
}

/// `glass-cli agent`: the Glass service's screen helper (ADR 0017). Runs as
/// SYSTEM in the session on the PC's screen; the service keeps the viewer's
/// connection and starts a new helper when that session changes.
pub fn agent(args: &[String]) -> Res<()> {
    helper::screen(args)
}

/// `glass-cli clip-agent`: the service's clipboard helper, as the signed-in
/// user (ADR 0017).
pub fn clip_agent(args: &[String]) -> Res<()> {
    helper::clipboard(args)
}

/// `glass-cli broker [--local] [--pin N] [--pipes NAME]`: the service's
/// broker in a console, for tests: helpers started by hand (`agent`,
/// `clip-agent` with the same `--pipes`) connect to it as this user.
pub fn broker_cli(args: &[String]) -> Res<()> {
    let me = pipe::current_user_sid().ok_or("couldn't read this user's id")?;
    broker::run(
        args,
        HostUi {
            event: Box::new(crate::print_event),
            line: Box::new(|l| println!("{l}")),
            report: Box::new(|_| {}),
            stop: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            end: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        },
        vec![me.clone()],
        vec![me],
        Box::new(|_| true),
    )
}

use glass_core::protocol::{
    TUNE_AWAKE_AREA, TUNE_AWAKE_BIG_KB, TUNE_AWAKE_IDLE_S, TUNE_AWAKE_LEVEL, TUNE_FIRST_SHARP_MS,
    TUNE_GPU_AWAKE, TUNE_LOAD_PCT, TUNE_PHOTOS, TUNE_REFERENCE, TUNE_REFINE_AFTER_INPUT_MS,
    TUNE_REFINE_AFTER_MS, TUNE_REFINE_MIN_KB, TUNE_SHARP_BIG_KB, TUNE_SHARP_SEND_MS,
    TUNE_STILL_AREA, TUNE_STILL_QP, TUNE_VIDEO_WAIT_MS,
};

/// The photo test's reference (ADR 0042): near-lossless, so what was shown
/// before it can be scored against it.
const REFERENCE_QP: u32 = 8;

/// What a host session's capture, encoding and input talk to: the viewer's
/// connection itself (the in-app host), or the broker over a pipe (the
/// service's screen helper, ADR 0017).
pub(crate) trait ViewerLink {
    fn viewer(&self) -> glass_core::net::ViewerHello;
    fn connected(&self) -> bool;
    fn streaming(&self) -> bool;
    fn take_keyframe_request(&self) -> bool;
    fn take_mode_request(&self) -> Option<(u8, bool)>;
    /// The viewer's video limit (bits/s, 0 = none), once each time it
    /// sends one (M5 rate control).
    fn take_video_rate(&self) -> Option<u32>;
    /// The viewer's trial value for `TUNE_*` `key` (used in scorecard
    /// sessions only).
    fn tuned(&self, key: u8) -> Option<u32>;
    /// When the viewer last pressed or let go of a key (µs; 0 never).
    fn last_key_us(&self) -> u64;
    /// The viewer's frame-rate cap (frames a second), if it set one.
    fn frame_cap(&self) -> Option<u32>;
    /// The viewer's refresh period (ns), and the send shift it asked for
    /// since the last call (µs; `Pace`, v20).
    fn pace_period_ns(&self) -> Option<u32>;
    fn take_pace_shift(&self) -> i32;
    /// The viewer lost every frame captured after this (µs), if it said
    /// so since the last call (`LostFrames`, v20).
    fn take_lost_frames(&self) -> Option<u64>;
    fn send_stream_change(&mut self, info: StreamInfo) -> std::io::Result<()>;
    fn input_seq(&self) -> u32;
    fn send_frame(&mut self, f: &OutFrame, data: &[u8]) -> std::io::Result<bool>;
    fn send_cursor(&mut self, s: &CursorShape) -> std::io::Result<()>;
    fn send_cursor_visible(&mut self, visible: bool, captured: bool) -> std::io::Result<()>;
    fn send_notice(&mut self, code: u8) -> std::io::Result<()>;
    /// Who's viewing, for the results.
    fn peer(&self) -> String;
    /// The viewer's name for itself, for the being-viewed notice.
    fn peer_name(&self) -> String;
    /// The connection's own counters (the broker keeps them otherwise).
    fn counters(&self) -> Option<glass_core::net::HostCounters>;
    /// The session, when this process runs the clipboard too (the in-app
    /// host; the service's clipboard runs as the user, in its own helper).
    fn clip_session(&self) -> Option<&HostSession>;
    /// Always tell the viewer the stream's parameters first: a helper that
    /// starts mid-session doesn't know what the last one sent.
    fn announce_stream(&self) -> bool;
    /// Why the viewer's connection ended, if not a goodbye (the helper's
    /// session lives in the broker, which reports it).
    fn end_reason(&self) -> Option<String> {
        None
    }
}

impl ViewerLink for HostSession {
    fn viewer(&self) -> glass_core::net::ViewerHello {
        self.viewer
    }
    fn connected(&self) -> bool {
        HostSession::connected(self)
    }
    fn streaming(&self) -> bool {
        HostSession::streaming(self)
    }
    fn take_keyframe_request(&self) -> bool {
        HostSession::take_keyframe_request(self)
    }
    fn take_mode_request(&self) -> Option<(u8, bool)> {
        HostSession::take_mode_request(self)
    }
    fn take_video_rate(&self) -> Option<u32> {
        HostSession::take_video_rate(self)
    }
    fn tuned(&self, key: u8) -> Option<u32> {
        HostSession::tuned(self, key)
    }
    fn last_key_us(&self) -> u64 {
        HostSession::last_key_us(self)
    }
    fn frame_cap(&self) -> Option<u32> {
        HostSession::frame_cap(self)
    }
    fn pace_period_ns(&self) -> Option<u32> {
        HostSession::pace_period_ns(self)
    }
    fn take_pace_shift(&self) -> i32 {
        HostSession::take_pace_shift(self)
    }
    fn take_lost_frames(&self) -> Option<u64> {
        HostSession::take_lost_frames(self)
    }
    fn send_stream_change(&mut self, info: StreamInfo) -> std::io::Result<()> {
        HostSession::send_stream_change(self, info)
    }
    fn input_seq(&self) -> u32 {
        HostSession::input_seq(self)
    }
    fn send_frame(&mut self, f: &OutFrame, data: &[u8]) -> std::io::Result<bool> {
        HostSession::send_frame(self, f, data)
    }
    fn send_cursor(&mut self, s: &CursorShape) -> std::io::Result<()> {
        HostSession::send_cursor(self, s)
    }
    fn send_cursor_visible(&mut self, visible: bool, captured: bool) -> std::io::Result<()> {
        HostSession::send_cursor_visible(self, visible, captured)
    }
    fn send_notice(&mut self, code: u8) -> std::io::Result<()> {
        HostSession::send_notice(self, code)
    }
    fn peer(&self) -> String {
        self.peer_tcp.to_string()
    }
    fn peer_name(&self) -> String {
        self.peer_name.clone()
    }
    fn counters(&self) -> Option<glass_core::net::HostCounters> {
        Some(HostSession::counters(self))
    }
    fn clip_session(&self) -> Option<&HostSession> {
        Some(self)
    }
    fn announce_stream(&self) -> bool {
        false
    }
    fn end_reason(&self) -> Option<String> {
        HostSession::end_reason(self)
    }
}

/// Where a host's messages go: the console (`glass host`) or the app's window.
pub struct HostUi {
    /// Pairing PINs, refusals and the like.
    pub event: Box<dyn FnMut(HostEvent) + Send>,
    /// Status lines.
    pub line: Box<dyn FnMut(&str) + Send>,
    /// A finished session's report.
    pub report: Box<dyn FnMut(&str) + Send>,
    /// Set (then wake the listener with a connection to its port) to stop.
    pub stop: Arc<std::sync::atomic::AtomicBool>,
    /// Set to end the current session only (sharing goes on).
    pub end: Arc<std::sync::atomic::AtomicBool>,
}

/// Injects a viewer's input on monitor `mon`. `blocked` counts what Windows
/// dropped while it was known to be blocking (an admin window in front, the
/// secure desktop); `remap` takes the monitor's new rectangle after a
/// resolution switch.
pub(crate) fn input_sink(
    mon: &capture::Monitor,
    follow: bool,
    blocked: Arc<AtomicU64>,
    blocking: Arc<AtomicU8>,
    remap: Arc<std::sync::Mutex<Option<inject::Rect>>>,
) -> glass_core::net::InputSink {
    let mut injector = inject::Injector {
        mapper: inject::Mapper::for_monitor(inject::Rect {
            left: mon.left,
            top: mon.top,
            width: mon.width as i32,
            height: mon.height as i32,
        }),
        failed: 0,
        pointer: (0, 0),
    };
    let mut follower = desktop::Follower::new();
    Box::new(move |action| {
        if let Ok(mut g) = remap.try_lock() {
            if let Some(r) = g.take() {
                injector.mapper = inject::Mapper::for_monitor(r);
            }
        }
        // The service's helper: put input on whichever desktop is showing
        // (the lock screen, a UAC prompt) once the capture thread is there.
        if follow {
            follower.check();
        }
        // Without admin rights Windows drops every injected event while an
        // admin window has focus, so a click can't move focus away. Try
        // bringing the clicked window forward instead (best effort).
        if blocking.load(Ordering::Relaxed) == glass_core::protocol::NOTICE_INPUT_BLOCKED_ELEVATED {
            if let InputAction::Button { down: true, .. } = action {
                blocker::try_focus_at(injector.pointer);
            }
        }
        let ok = injector.inject(&action);
        if !ok || blocking.load(Ordering::Relaxed) != 0 {
            blocked.fetch_add(1, Ordering::Relaxed);
        }
    })
}

/// Shares this PC until `ui.stop` is set (the window's "Share this PC").
pub fn host_with(args: &[String], ui: HostUi) -> Res<()> {
    let HostUi {
        event,
        line,
        report: mut on_report,
        stop,
        end,
    } = ui;
    let line = std::sync::Mutex::new(line);
    let say = |s: &str| (line.lock().unwrap_or_else(|e| e.into_inner()))(s);
    macro_rules! say {
        ($($t:tt)*) => { say(&format!($($t)*)) };
    }
    let a = parse(args)?;
    d3d::init_process();
    disable_quick_edit();
    let monitors = capture::monitors()?;
    let mon = monitors
        .get(a.monitor)
        .ok_or_else(|| format!("no monitor {} (see `glass list`)", a.monitor))?;
    let gpu = d3d::Gpu::new_nvidia()?;
    let device = crate::device()?;
    let ask: Option<glass_core::net::AskFn> = if a.ask {
        Some(Box::new(|p| {
            use std::io::BufRead;
            println!("\nAllow \"{}\" to view and control this PC? [y/N]", p.name);
            let mut line = String::new();
            let _ = std::io::stdin().lock().read_line(&mut line);
            matches!(line.trim(), "y" | "Y" | "yes")
        }))
    } else {
        None
    };
    let opts = HostOptions {
        fixed_pin: a.pin.clone(),
        ask,
        events: event,
        host_os: glass_core::protocol::HOST_OS_WINDOWS,
        // 4:4:4 switchable mid-session; view modes need a virtual display (M7).
        // No view switching mid-session (see `media_session`): the view is
        // the one the viewer asks for when it connects.
        // View modes mid-session: the virtual display resized in place.
        host_caps: glass_core::protocol::HOST_CAP_444
            | glass_core::protocol::HOST_CAP_SCORECARD
            | glass_core::protocol::HOST_CAP_RFI
            | if vdisplay::installed() && a.virtual_display {
                glass_core::protocol::HOST_CAP_VIEW_MODES
            } else {
                0
            },
        anywhere: a.anywhere,
        tests: Some(Box::new(|plan, _from| start_test_here(plan))),
    };
    let mut listener = if a.local {
        HostListener::bind_on(std::net::Ipv4Addr::LOCALHOST, a.port, device.clone(), opts)?
    } else {
        HostListener::bind(a.port, device.clone(), opts)?
    };
    let mut head = String::new();
    let _ = writeln!(
        head,
        "{} | host: monitor [{}] {} {}x{} @ {} Hz on {} | HEVC {} {} Mbps | port {}",
        crate::banner(),
        a.monitor,
        mon.name,
        mon.width,
        mon.height,
        mon.refresh_hz,
        gpu.name,
        if a.chroma444 { "4:4:4" } else { "4:2:0" },
        a.mbps,
        listener.port()
    );
    say!("{}", head.trim_end());
    let lan = lan_ip();
    let ip = lan.map_or("(unknown)".to_string(), |ip| ip.to_string());
    let id = fingerprint_short(&device.fingerprint());
    say!(
        "This PC: \"{}\", id {id}. Only paired devices can connect; everything is encrypted.",
        device.name
    );
    say!("On the Mac, open Glass and pick this PC (or type {ip}).");
    let paired = device
        .peers()
        .iter()
        .filter(|p| p.roles & glass_core::identity::ROLE_VIEWER != 0)
        .count();
    if paired == 0 {
        say!("No device is paired yet: connecting from the Mac shows a PIN here to type there.");
    } else {
        say!("{paired} paired device(s) (`glass devices` lists them, `glass forget NAME` removes one).");
    }
    if a.ask {
        say!("You'll be asked before each connection (--ask).");
    }
    say!("(Allow Glass through Windows Firewall on private networks if asked.)");
    if blocker::self_elevated() {
        say!("Running as administrator: the Mac can control admin windows too (not UAC prompts or the lock screen).");
    } else {
        say!("Not running as administrator: Windows blocks the Mac's input while an admin window (e.g. Task Manager) is in front.");
        say!("(Start host.cmd and answer Yes when Windows asks, or right-click it > Run as administrator.)");
    }
    if !a.local {
        let v4 = match lan {
            Some(std::net::IpAddr::V4(v4)) => Some(v4),
            _ => None,
        };
        let _ = v4; // the record's address comes from `netif`, kept up to date
        if let Err(e) = mdns::advertise_kept(&device.name, listener.port(), &id) {
            say!("(Not listed on the network: {e}. Type the address on the Mac instead.)");
        }
    }

    let mut mon_now = mon.clone();
    while !stop.load(Ordering::Relaxed) {
        // Found afresh by name each time: a session with the virtual display
        // rearranges the screens, and the old handle no longer captures
        // (10 Dec: sharing then stopped after every session from the Mac).
        if let Some(m) = capture::monitors()
            .ok()
            .and_then(|v| v.into_iter().find(|m| m.name == mon_now.name))
        {
            mon_now = m;
        }
        let mon = &mon_now;
        let mut cap = capture_again(&gpu, mon, a.desktops)?;
        let (w, h) = cap.size();
        let info = StreamInfo {
            codec: CODEC_HEVC,
            chroma: if a.chroma444 { CHROMA_444 } else { CHROMA_420 },
            width: w as u16,
            height: h as u16,
            fps: mon.refresh_hz as u16,
            mode: glass_core::protocol::MODE_HOST_SCREEN, // LATER(M7): IddCx virtual display
        };
        say!("\nWaiting for a viewer on port {} ...", listener.port());
        let blocked = Arc::new(AtomicU64::new(0));
        let blocking = Arc::new(AtomicU8::new(0));
        let remap = Arc::new(std::sync::Mutex::new(None));
        let sink = input_sink(
            mon,
            a.desktops,
            blocked.clone(),
            blocking.clone(),
            remap.clone(),
        );
        let accepted = listener.accept(info, sink);
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let mut session = match accepted {
            Ok(Some(s)) => s,
            Ok(None) => continue, // pairing or refusal, already reported
            Err(e) => {
                say!("A connection attempt failed: {e}");
                continue;
            }
        };
        if mdns::registered() == Some(false) {
            say!("(Listing on the network failed; type the address on the Mac.)");
        }
        say!(
            "Viewer connected: \"{}\" from {} (encrypted)",
            session.peer_name,
            session.peer_tcp.ip()
        );
        let body = media_session(
            &gpu,
            mon,
            &a,
            &mut cap,
            &mut session,
            &remap,
            &blocking,
            &blocked,
            &stop,
            &end,
            &say,
        )?;
        end.store(false, Ordering::Relaxed);
        drop(session); // releases anything the viewer still held
        let report = format!("{head}{body}");
        say!("{report}");
        on_report(&report);
        if let Some(path) = &a.log {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)?;
            writeln!(f, "{report}")?;
            say!("(appended to {path})");
        }
    }
    mdns::unadvertise();
    Ok(())
}

/// Capture on `mon` again after the screens changed: found afresh by name
/// (its handle goes stale when Windows rearranges its screens: m5-test19's
/// fallback failed on it and the service's helper restarted six times),
/// retried for a moment while Windows settles.
pub(crate) fn capture_again(
    gpu: &d3d::Gpu,
    mon: &capture::Monitor,
    desktops: bool,
) -> Res<capture::Capture> {
    let mut last = String::new();
    for _ in 0..12 {
        let now = capture::monitors()?;
        let m = now
            .iter()
            .find(|m| m.name == mon.name)
            .or_else(|| now.iter().find(|m| m.primary))
            .cloned();
        if let Some(m) = m {
            match capture::Capture::start(gpu, &m, desktops) {
                Ok(c) => return Ok(c),
                Err(e) => last = e.to_string(),
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    Err(format!("couldn't capture this PC's screen again: {last}").into())
}

/// `glass-cli nvenc-test`: see `nvenc::self_test`.
pub fn nvenc_test(args: &[String]) -> Res<()> {
    nvenc::self_test(args)
}

pub fn decode444_test(args: &[String]) -> Res<()> {
    decode444::self_test(args)
}

/// Where this machine's session logs are, for a results-only connection
/// (v16): its own logs, the service's last session, and (when this is the
/// service, as SYSTEM) the signed-in users' logs.
/// A test session a paired device asked for (ADR 0038), when this PC's
/// Glass allows them (Settings): `glass-cli connect …` from beside this
/// program, in this user's session. Busy while the last one still runs.
pub fn start_test_here(plan: &glass_core::testreq::TestPlan) -> u8 {
    use glass_core::protocol::{TEST_BUSY, TEST_FAILED, TEST_NOT_ALLOWED, TEST_STARTED};
    use std::os::windows::process::CommandExt;
    // The viewer and when it should have ended by (past that it's stuck).
    static RUNNING: std::sync::Mutex<Option<(std::process::Child, std::time::Instant)>> =
        std::sync::Mutex::new(None);
    let allowed = app::tests_allowed();
    glass_core::testreq::set_allowed(allowed); // for the results' note
    if !allowed {
        return TEST_NOT_ALLOWED;
    }
    let mut running = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((c, by)) = running.as_mut() {
        if matches!(c.try_wait(), Ok(None)) {
            if std::time::Instant::now() < *by {
                return TEST_BUSY;
            }
            let _ = c.kill();
        }
    }
    let Some(cli) = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|d| d.join("glass-cli.exe")))
    else {
        return TEST_FAILED;
    };
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    match std::process::Command::new(cli)
        .args(plan.connect_args())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
    {
        Ok(c) => {
            let secs = if plan.seconds > 0 {
                plan.seconds as u64
            } else {
                60
            };
            *running = Some((
                c,
                std::time::Instant::now() + std::time::Duration::from_secs(secs + 60),
            ));
            TEST_STARTED
        }
        Err(_) => TEST_FAILED,
    }
}

pub fn register_results() {
    use glass_core::results::add_dir;
    add_dir(slog::dir());
    add_dir(service::data_dir().join("agent-results.txt"));
    let users = std::path::PathBuf::from(
        std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into()) + "\\Users",
    );
    if let Ok(rd) = std::fs::read_dir(users) {
        for e in rd.flatten() {
            let d = e
                .path()
                .join("AppData")
                .join("Local")
                .join("Glass")
                .join("logs");
            if d.is_dir() {
                add_dir(d);
            }
        }
    }
}

/// One viewer's session on this screen: match its resolution where the
/// screen offers a better mode (M3f), stream until it goes, put the screen
/// back. Returns the results (after the header line).
#[allow(clippy::too_many_arguments)]
pub(crate) fn media_session<V: ViewerLink>(
    gpu: &d3d::Gpu,
    mon: &capture::Monitor,
    a: &Args,
    cap: &mut capture::Capture,
    session: &mut V,
    remap: &std::sync::Mutex<Option<inject::Rect>>,
    blocking: &AtomicU8,
    blocked: &AtomicU64,
    stop: &std::sync::atomic::AtomicBool,
    end: &std::sync::atomic::AtomicBool,
    say: &dyn Fn(&str),
) -> Res<String> {
    let (mut w, mut h) = cap.size();
    let mut fps = mon.refresh_hz;
    let mut switched = None;
    // The virtual display, if installed (ADR 0030): the only screen while
    // viewed, at the size the view mode asks for; the PC's own monitor goes
    // dark meanwhile (the user's choice).
    let mut virt_note = String::new();
    // The scorecard (ADR 0033): the test scene at the viewer's size and
    // refresh instead of this screen; nothing here changes.
    let scorecard = session.viewer().caps & glass_core::protocol::CAP_SCORECARD != 0;
    // The being-viewed notice on this PC's own screens (ADR 0041), for
    // whoever sits at it; not for the scorecard's test scene.
    let _notice = (!scorecard).then(|| notice::Notice::start(&session.peer_name(), &mon.name));
    if scorecard {
        let v = session.viewer();
        let (sw, sh) = if v.display_w > 0 && v.display_h > 0 {
            (v.display_w as u32, v.display_h as u32)
        } else {
            (w, h)
        };
        let hz = if v.refresh_hz > 0 {
            v.refresh_hz as u32
        } else {
            fps
        };
        *cap = capture::Capture::Scene(Box::new(scene::SceneSource::new(&gpu.device, sw, sh, hz)?));
        (w, h) = cap.size();
        fps = hz;
        say(&format!(
            "Scorecard: showing the test scene at {w}x{h}, {fps} Hz."
        ));
        virt_note = format!(
            "scorecard: the test scene at {w}x{h} @ {fps} Hz instead of this PC's screen (ADR 0033)"
        );
    }
    // View modes (the viewer's Ctrl+Alt+Shift+R or menu): each one is the
    // virtual display at another size, rebuilt when the viewer switches.
    let modes = vdisplay::installed() && !scorecard && a.virtual_display;
    vscreen::DOUBLE_REFRESH.store(a.vd_double, Ordering::Relaxed);
    let mut mode = session.viewer().mode;
    let mut chroma_pref: Option<bool> = None;
    let (base_w, base_h, base_fps) = (w, h, fps);
    let mut report = String::new();
    let mut blocked_by: Vec<String> = Vec::new();
    let mut blocked_us = 0u64;
    // The virtual display stays for the whole session; a view change
    // resizes it in place (m5-test45: making it again at each change failed
    // and left it on). Every view's size goes into the driver's settings up
    // front, so the sizes are there whenever the driver (re)starts.
    let mut virt: Option<vscreen::Session> = None;
    let mut shown_mode = mode;
    // Auto resolution (§5e): the ladder's rung (0: full size).
    let auto_res = session.viewer().caps & glass_core::protocol::CAP_AUTO_RES != 0;
    let mut rung = 0usize;
    // The last session part was sent shrunk (the viewer is told the size
    // again when that changes).
    let mut was_scaled = false;
    // The session's frame numbers, across its parts.
    let mut frame_id = 0u32;
    // The last session part ended for the capture's new size (the view
    // unchanged): the next one keeps the capture.
    let mut same_again = false;
    let mut shown_rung = 0usize;
    let sized = |mode: u8, rung: usize, v: &glass_core::net::ViewerHello| {
        vscreen::size_for(mode, v, (mon.width, mon.height)).map(|(w, h, hz)| {
            let (w, h) = glass_core::resladder::rung_size(w, h, rung);
            (w, h, hz)
        })
    };
    if modes {
        use glass_core::protocol::{
            MODE_FIT, MODE_FIT_LARGER, MODE_FIT_MORE_SPACE, MODE_HOST_SCREEN,
        };
        let v = session.viewer();
        for m in [
            MODE_HOST_SCREEN,
            MODE_FIT_LARGER,
            MODE_FIT_MORE_SPACE,
            MODE_FIT,
        ] {
            if m == mode {
                continue;
            }
            if let Some((vw, vh, hz)) = vscreen::size_for(m, &v, (mon.width, mon.height)) {
                let _ = vdisplay::note_mode(vw, vh, hz, &gpu.name);
            }
        }
        if auto_res {
            for r in (1..glass_core::resladder::RUNGS.len()).rev() {
                if let Some((vw, vh, hz)) = sized(mode, r, &v) {
                    let _ = vdisplay::note_mode(vw, vh, hz, &gpu.name);
                }
            }
        }
    }
    loop {
        if virt.is_none() {
            (w, h, fps) = (base_w, base_h, base_fps);
        }
        let again = std::mem::take(&mut same_again);
        if let (true, true) = (again, virt.is_some()) {
            // The same view again: the capture followed the screen to a new
            // size; carry on with it at that size.
            (w, h) = cap.size();
        } else if let (true, Some(vs)) = (modes, virt.as_ref()) {
            let v = session.viewer();
            let size = sized(mode, rung, &v);
            let resized = size.is_some_and(|(vw, vh, hz)| vs.resize(vw, vh, hz));
            // Wait until Windows shows the new size, then capture: after a
            // fixed 200 ms (m5-test74, the Mac viewing QUIETPC22) capture
            // sometimes started at the old size, every frame was skipped
            // as the wrong size, the picture froze and the pointer mapped
            // to the new size. Up to 2 s.
            let mut found = None;
            let mut waited_ms = 0;
            for i in 0..40 {
                waited_ms = i * 50;
                found = capture::monitors()?.into_iter().find(|m| m.name == vs.name);
                let at = matches!((&found, size), (Some(m), Some((vw, vh, _))) if m.width == vw && m.height == vh);
                if !resized || at {
                    if resized && i > 0 {
                        std::thread::sleep(std::time::Duration::from_millis(100));
                    }
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            // Already at the size (captured again after frames of another
            // size): not a refusal.
            let at_size = matches!((&found, size), (Some(m), Some((vw, vh, _))) if m.width == vw && m.height == vh);
            let shown_note = found
                .as_ref()
                .map_or("?".into(), |m| format!("{}x{}", m.width, m.height));
            match found.map(|nm| capture_again(gpu, &nm, a.desktops).map(|c| (nm, c))) {
                Some(Ok((nm, c))) => {
                    *cap = c;
                    (w, h) = cap.size();
                    fps = nm.refresh_hz.max(1);
                    *remap.lock().unwrap_or_else(|e| e.into_inner()) = Some(inject::Rect {
                        left: nm.left,
                        top: nm.top,
                        width: nm.width as i32,
                        height: nm.height as i32,
                    });
                }
                _ => {
                    say("The virtual display went away: ending the session.");
                    break;
                }
            }
            if resized || at_size {
                let why = if rung != shown_rung {
                    format!(
                        "auto resolution, {}% (the link's limit)",
                        glass_core::resladder::RUNGS[rung]
                    )
                } else {
                    vscreen::mode_label(mode).to_string()
                };
                shown_mode = mode;
                shown_rung = rung;
                say(&format!(
                    "Virtual display resized to {w}x{h} at {fps} Hz for the viewer ({why})."
                ));
                let _ = writeln!(
                    report,
                    "  view changed ({why}): asked {}, Windows showed {} after {waited_ms} ms; captured at {w}x{h} @ {fps} Hz\n",
                    size.map_or("?".into(), |(a, b, _)| format!("{a}x{b}")),
                    shown_note,
                );
            } else {
                say(&format!(
                    "The virtual display doesn't have the size for {} yet (it's added for when its driver next starts): the view stays {}.",
                    vscreen::mode_label(mode),
                    vscreen::mode_label(shown_mode)
                ));
                let _ = writeln!(
                    report,
                    "  view change to {} refused: the virtual display doesn't offer that size until its driver restarts\n",
                    vscreen::mode_label(mode)
                );
                mode = shown_mode;
                rung = shown_rung;
            }
        } else if modes {
            let v = session.viewer();
            match vscreen::size_for(mode, &v, (mon.width, mon.height)) {
                None => {
                    virt_note = "virtual display: not used (the viewer didn't say its size)".into()
                }
                Some((vw, vh, hz)) => match vscreen::Session::start(vw, vh, hz, gpu, a.desktops) {
                    Ok(vs) => {
                        let found = capture::monitors()?.into_iter().find(|m| m.name == vs.name);
                        match found.map(|nm| capture_again(gpu, &nm, a.desktops).map(|c| (nm, c))) {
                            Some(Ok((nm, c))) => {
                                *cap = c;
                                (w, h) = cap.size();
                                fps = nm.refresh_hz.max(1);
                                *remap.lock().unwrap_or_else(|e| e.into_inner()) =
                                    Some(inject::Rect {
                                        left: nm.left,
                                        top: nm.top,
                                        width: nm.width as i32,
                                        height: nm.height as i32,
                                    });
                                say(&format!(
                                    "Virtual display: {w}x{h} at {fps} Hz for the viewer ({}); this PC's monitor is off while viewed.",
                                    vscreen::mode_label(mode)
                                ));
                                virt_note = format!(
                                    "virtual display: {w}x{h} @ {fps} Hz, {} (the viewer's {}x{} at {}%), this PC's monitor off while viewed",
                                    vscreen::mode_label(mode),
                                    v.display_w,
                                    v.display_h,
                                    v.scale_pct
                                );
                                virt = Some(vs);
                                shown_mode = mode;
                            }
                            other => {
                                drop(vs);
                                let why = match other {
                                    Some(Err(e)) => e.to_string(),
                                    _ => "its screen wasn't found".into(),
                                };
                                virt_note = format!(
                                    "virtual display: not used ({why}); this PC's own screen instead"
                                );
                                *cap = capture_again(gpu, mon, a.desktops)?;
                            }
                        }
                    }
                    Err(e) => {
                        virt_note =
                            format!("virtual display: not used ({e}); this PC's own screen instead")
                    }
                },
            }
        }
        if a.match_res && virt.is_none() && !scorecard && switched.is_none() {
            let v = session.viewer();
            if let Some(cur) = display::current(&mon.name) {
                let best = display::best(
                    &display::modes(&mon.name),
                    v.display_w as u32,
                    v.display_h as u32,
                    cur,
                );
                if let Some(m) = best {
                    if display::switch(&mon.name, m) {
                        switched = Some(cur);
                        std::thread::sleep(std::time::Duration::from_millis(400));
                        let now = capture::monitors()?
                            .into_iter()
                            .find(|x| x.name == mon.name);
                        if let Some(nm) = now {
                            *cap = capture::Capture::start(gpu, &nm, a.desktops)?;
                            (w, h) = cap.size();
                            fps = nm.refresh_hz;
                            *remap.lock().unwrap_or_else(|e| e.into_inner()) = Some(inject::Rect {
                                left: nm.left,
                                top: nm.top,
                                width: nm.width as i32,
                                height: nm.height as i32,
                            });
                            say(&format!(
                                "Matched the viewer: this screen is {}x{} for now (was {}x{}).",
                                w, h, cur.width, cur.height
                            ));
                        }
                    }
                }
            }
        }
        // What's actually captured (a frame of another size is skipped).
        if !scorecard {
            (w, h) = cap.size();
        }
        // Auto resolution without the virtual display (m5-test74): this
        // PC's screen captured at its size, sent at the rung's, shrunk on
        // the GPU.
        let scaled =
            (virt.is_none() && rung > 0).then(|| glass_core::resladder::rung_size(w, h, rung));
        match &virt {
            Some(vs) => notice::set_view(&vs.name, true),
            None => notice::set_view(&mon.name, false),
        }
        let session_result = run_session(
            gpu,
            cap,
            session,
            a,
            (w, h),
            scaled,
            fps,
            View {
                mode: if virt.is_some() {
                    mode
                } else {
                    glass_core::protocol::MODE_HOST_SCREEN
                },
                // Mid-session with the virtual display: resized in place
                // (above). Without it, the view is this PC's screen.
                switchable: virt.is_some(),
                chroma444: chroma_pref,
                auto_res,
                full: if virt.is_some() {
                    vscreen::size_for(mode, &session.viewer(), (mon.width, mon.height))
                        .map_or((w, h), |(fw, fh, _)| (fw, fh))
                } else {
                    (w, h)
                },
                rung,
            },
            switched.is_some() || virt.is_some() || scorecard || was_scaled || scaled.is_some(),
            blocking,
            stop,
            end,
            &mut frame_id,
        );
        was_scaled = scaled.is_some();
        let ending = !matches!(&session_result, Ok((_, _, _, Some(_)))) || !session.connected();
        if ending {
            if let Some(vs) = virt.take() {
                // The PC's own screens back (even if the session failed),
                // and capture on them for whatever comes next.
                drop(vs);
                std::thread::sleep(std::time::Duration::from_millis(500));
                *remap.lock().unwrap_or_else(|e| e.into_inner()) = None;
                if let Ok(c) = capture_again(gpu, mon, a.desktops) {
                    *cap = c;
                }
                say("This PC's monitor is back.");
            }
        }
        // The screen again once the scorecard is over (not between its
        // parts: trial `scale` starts a second part on the scene).
        if scorecard && ending {
            if let Ok(c) = capture_again(gpu, mon, a.desktops) {
                *cap = c;
            }
        }
        let (r, by, us, next) = session_result?;
        report.push_str(&r);
        if !virt_note.is_empty() {
            let _ = writeln!(report, "  {virt_note}");
        }
        for b in by {
            if !blocked_by.contains(&b) {
                blocked_by.push(b);
            }
        }
        blocked_us += us;
        match next {
            Some((m, c, r)) if session.connected() => {
                same_again = m == mode && r == rung;
                if m != mode {
                    say(&format!(
                        "The viewer switched the view to {}.",
                        vscreen::mode_label(m)
                    ));
                }
                mode = m;
                rung = r;
                chroma_pref = Some(c);
            }
            _ => break,
        }
    }
    if let Some(orig) = switched {
        display::restore(&mon.name);
        let _ = writeln!(
            report,
            "  resolution: matched the viewer at {}x{} (this screen is {}x{}; put back)",
            w, h, orig.width, orig.height
        );
        say(&format!("Screen back to {}x{}.", orig.width, orig.height));
    }
    if notice::END.load(Ordering::Relaxed) {
        let _ = writeln!(
            report,
            "  ended on this PC: Disconnect on its being-viewed notice"
        );
    }
    if let Some(counters) = session.counters() {
        let ic = counters.input;
        let _ = writeln!(
            report,
            "  input: {} packets | {} keys, {} clicks, {} scrolls, {} moves | repaired {}",
            ic.packets, ic.keys, ic.clicks, ic.scrolls, ic.moves, ic.repaired
        );
        let _ = writeln!(
            report,
            "  rejected UDP datagrams (failed decryption or replays): {}",
            counters.rejected_datagrams
        );
        let _ = writeln!(
            report,
            "  network listing (m5-test174): {}",
            mdns::summary()
        );
    }
    let _ = writeln!(
        report,
        "  input blocked by Windows: {} actions over {:.1} s{}",
        blocked.load(Ordering::Relaxed),
        blocked_us as f64 / 1e6,
        if blocked_by.is_empty() {
            String::new()
        } else {
            format!(" ({})", blocked_by.join(", "))
        }
    );
    Ok(report)
}

/// The view a run of the session shows: the mode it tells the viewer,
/// whether the viewer can switch (a virtual display), and the colour to
/// keep from the run before (`None`: what the viewer asked for).
struct View {
    mode: u8,
    switchable: bool,
    chroma444: Option<bool>,
    /// Auto resolution (`CAP_AUTO_RES`, the virtual display only): the
    /// view's full size and the ladder's rung now.
    auto_res: bool,
    full: (u32, u32),
    rung: usize,
}

/// A run's report, what blocked input (names, µs), and the view and colour
/// the viewer switched to, if that's why it ended.
type RunEnd = (String, Vec<String>, u64, Option<(u8, bool, usize)>);

#[allow(clippy::too_many_arguments)]
fn run_session<V: ViewerLink>(
    gpu: &d3d::Gpu,
    cap: &mut capture::Capture,
    session: &mut V,
    a: &Args,
    (w, h): (u32, u32),
    scaled: Option<(u32, u32)>,
    fps: u32,
    view: View,
    resized: bool,
    blocking: &AtomicU8,
    stop: &std::sync::atomic::AtomicBool,
    end: &std::sync::atomic::AtomicBool,
    frame_id: &mut u32,
) -> Res<RunEnd> {
    // Keep the newest frame captured while waiting: a still screen sends
    // nothing new, so it's the viewer's first picture (m3f-test13: nothing
    // showed until something changed on the host). The service's capture
    // starts again for a fresh full frame.
    cap.refresh();
    let mut first = None;
    while let Some(f) = cap.next_frame()? {
        first = Some(f);
    }
    // A picture to start with, even from a still screen (m5-test18: a
    // session after the screens changed sent nothing for 35 s).
    for _ in 0..10 {
        if first.is_some() {
            break;
        }
        cap.wait(50);
        while let Some(f) = cap.next_frame()? {
            first = Some(f);
        }
    }
    // Sent smaller than captured (auto resolution without the virtual
    // display): shrunk on the GPU. If that can't start, the full size.
    let cap_size = (w, h);
    let (mut scaler, scale_note) = match scaled.filter(|&s| s != cap_size) {
        Some(s) => match scale::Scaler::new(&gpu.device, cap_size, s) {
            Ok(sc) => (Some(sc), String::new()),
            Err(e) => (
                None,
                format!("auto resolution without the virtual display: not shrunk ({e})"),
            ),
        },
        None => (None, String::new()),
    };
    let (w, h) = scaler.as_ref().map_or(cap_size, |s| s.dst);
    let make = |chroma444: bool| {
        nvenc::Video::new(
            &gpu.device,
            &encode::Config {
                width: w,
                height: h,
                fps: fps.max(1),
                bitrate: a.mbps as i64 * 1_000_000,
                chroma444,
                keep_last: true,
            },
        )
    };
    let info = |chroma444: bool| StreamInfo {
        codec: CODEC_HEVC,
        chroma: if chroma444 { CHROMA_444 } else { CHROMA_420 },
        width: w as u16,
        height: h as u16,
        fps: fps as u16,
        mode: view.mode,
    };
    // Colour: what the viewer asked for if it can decode 4:4:4 (M3d);
    // otherwise 4:2:0. `--chroma` only sets what Welcome announced.
    let v = session.viewer();
    let can_444 = v.caps & glass_core::protocol::CAP_HEVC_444 != 0;
    let mut chroma444 = can_444
        && view
            .chroma444
            .unwrap_or(v.caps & glass_core::protocol::CAP_PREFER_420 == 0);
    let mut next_view: Option<(u8, bool, usize)> = None;
    // Since when every frame captured has been another size (µs; 0 none).
    let mut wrong_size_since = 0u64;
    let mut ladder = glass_core::resladder::ResLadder::new(view.rung);
    // The viewer's values (SPEC section 0, "Good enough"): a trial's, or
    // its saved tuning (m5-test140, any session), so a better setting is
    // kept without a new build. Only a paired viewer sends them.
    let tuned = |session: &V, key: u8, default: u64| -> u64 {
        session.tuned(key).map_or(default, |v| v as u64)
    };
    // The test sessions' own asks (photos, references): theirs only.
    let trials =
        v.caps & (glass_core::protocol::CAP_SCORECARD | glass_core::protocol::CAP_TRIALS) != 0;
    if chroma444 != a.chroma444 || resized || session.announce_stream() {
        session.send_stream_change(info(chroma444))?;
    }
    let mut enc = make(chroma444)?;
    let mut run = HostRun::new();
    // Frame numbers go on from the last session part: they started at 0
    // again after each view change, and the viewer took every frame of
    // the new part as late (the Mac: 15036 late packets, the first view
    // forever; m5-test81).
    run.frame_id = *frame_id;
    run.first_frame_id = *frame_id;
    run.chroma444 = chroma444;
    run.encoder = format!(
        "{} {}",
        enc.describe(),
        if chroma444 { "4:4:4" } else { "4:2:0" }
    );
    let mut pointer = cursor::CursorWatch::new();
    let mut watch = blocker::BlockerWatch::new();
    let mut blocked_since = None;
    // The clipboard, both ways (M5c), when this process runs it: a thread
    // of its own, talking to the session's clipboard link.
    // Not in a scorecard session: its file part uses the link itself.
    let share = a.clipboard
        && v.caps & (glass_core::protocol::CAP_SCORECARD | glass_core::protocol::CAP_TRIALS) == 0;
    let clip_here = share && session.clip_session().is_some();
    let _clip = session.clip_session().filter(|_| share).map(|s| {
        s.set_file_dir(Some(clip::file_dir(a.desktops, "host")));
        clip::ClipSync::start(s.clip_link(), false)
    });
    // The sound (M4b), when this process hosts the session itself; the
    // speakers stay silent here meanwhile.
    let sound = session
        .clip_session()
        .map(|s| sound::Capture::start(s.audio_out(), true));
    let t0 = clock::now_us();
    let log = session.counters().map(|_| slog::SessionLog::start("host"));
    let mut next_log = t0 + slog::EVERY_US;
    let mut pending_idr = true;
    // The frame-rate cap: twice the viewer's refresh (it says in Hello),
    // never more than this screen's. Exactly its refresh (m5-test1..3)
    // made motion uneven: this PC's clock and the viewer's screen drift
    // against each other, so some refreshes got a fresh frame and some an
    // old one. At twice, the viewer always has a fresh one to pick at its
    // refresh, without the load of everything (165 fps: m4b-test2's full
    // queue). 90 % of the interval.
    let viewer_hz = session.viewer().refresh_hz as u32;
    // `send1x` (m5-test171, a trial): at the viewer's refresh, for a
    // viewer whose send-timing lock keeps the two clocks in step; a Mac
    // decoded twice the pictures it showed.
    let send_1x = session.tuned(glass_core::protocol::TUNE_SEND_REFRESH) == Some(1);
    let full_hz = if viewer_hz == 0 {
        fps
    } else if send_1x {
        viewer_hz.min(fps.max(1))
    } else {
        (viewer_hz * 2).min(fps.max(1))
    };
    // Under a viewer's limit, its own refresh (half): the first, free lever.
    let low_hz = if viewer_hz == 0 {
        fps
    } else {
        viewer_hz.min(fps.max(1))
    };
    let mut send_hz = full_hz;
    let mut min_gap = 900_000 / send_hz.max(1) as u64;
    // The slot grid: frames go at the previous slot + one gap, not "90 % of
    // a gap after the last one went", so the spacing doesn't wobble with
    // capture and loop timing (m5-test45: interval sd 3 ms at an even
    // 55 fps). A frame later than a whole slot starts the grid again.
    // Only at a lowered rate (frames several refreshes apart): at the full
    // rate it fought the capture's own timing (loopback: 61 late per 1000
    // against 24-44).
    // v20: the grid is whole refreshes of the viewer's screen, at its
    // exact period, moved by the shifts it asks for so frames come ready
    // just before its refreshes (`phaselock`).
    let slot = |last: u64, now: u64, hz: u32, (period, shift): (u32, i32)| -> u64 {
        let gap = glass_core::phaselock::grid_gap_us(hz, period);
        if hz < low_hz && last > 0 && now.saturating_sub(last) < gap * 2 {
            let shift = shift.clamp(-(gap as i32) / 4, gap as i32 / 4);
            ((last + gap).max(now.saturating_sub(gap / 2)) as i64 + shift as i64) as u64
        } else {
            now
        }
    };
    // A shift is spread over frames, at most `PACE_STEP_US` each, so no
    // single interval is visibly uneven (m5-test55: whole shifts of up to
    // 4.5 ms in one frame, 11.4 late per 1000 against 3.8-9.5).
    const PACE_STEP_US: i32 = 250;
    let pace_pending = std::cell::Cell::new(0i32);
    let pace = |s: &V| {
        let asked = s.take_pace_shift();
        // Only in a trial that turns it on (`TUNE_PACE`).
        if tuned(s, glass_core::protocol::TUNE_PACE, 0) != 1 {
            return (0, 0);
        }
        let p = pace_pending
            .get()
            .saturating_add(asked)
            .clamp(-20_000, 20_000);
        let step = p.clamp(-PACE_STEP_US, PACE_STEP_US);
        pace_pending.set(p - step);
        (s.pace_period_ns().unwrap_or(0), step)
    };
    // The encoder's own lever: when a frame takes longer to encode than 80 %
    // of the gap between frames, the next step down (the viewer's refresh,
    // then half, a third); each is a whole number of the viewer's refreshes,
    // so motion stays even instead of frames going late at random. Up again
    // after 1 s with room (m5-test37's scorecard: the RTX 2060 took 18 ms a
    // frame for a 4:4:4 scroll at 165 Hz, and 669 of 1000 refreshes missed).
    let load_steps: Vec<u32> = {
        let mut v = vec![full_hz];
        if viewer_hz > 0 {
            for k in 1..=3 {
                let hz = (viewer_hz / k).max(1);
                if hz < *v.last().unwrap_or(&u32::MAX) {
                    v.push(hz);
                }
            }
        }
        v
    };
    let mut load_level = 0usize;
    let mut load_changed_us = 0u64;
    // Over the line since (one big frame, a page or a card changing, isn't
    // a load: it has to last 0.3 s).
    let mut load_over_since: Option<u64> = None;
    let ours = a.mbps as i64 * 1_000_000;
    let mut limit: Option<i64> = None;
    let mut last_step_us = 0u64;
    let mut last_sent = 0u64;
    let mut held: Option<u64> = None;
    // Still-picture refinement (M7, brought forward): when the screen stops
    // changing, the last picture is encoded again a few times, so detail
    // that a squeezed bitrate left out arrives once there's room (an image
    // opened on a weak link sharpens in a moment instead of staying blocky).
    let mut last_change_us = 0u64;
    // The last change that counts for "still, then a new picture"
    // (`TUNE_STILL_AREA`; unset: every change).
    let mut last_big_change_us = 0u64;

    let mut refines_left = 0u32;
    let mut last_refine_us = 0u64;
    // What the changes since the last one cost: a clock ticking or a pointer
    // blinking (a few KB) doesn't need a sharp copy; a photo opening does.
    let mut changed_bytes = 0usize;
    // The sharp-big trial: until when a big frame is the new picture, and
    // whether it has had its quality frame.
    let mut big_window_until = 0u64;
    let mut big_sent = false;
    // The video-wait trial: the last few frames' arrival times.
    let mut arrivals = [0u64; 16];
    let mut arrival_i = 0usize;
    // The photo test (ADR 0042): the last reference asked for, photos made.
    let mut reference_seen: Option<u32> = None;
    let mut photos_made = false;
    // The `TUNE_GPU_AWAKE` setting's worker, at its level.
    let mut awake: Option<gpuclock::Awake> = None;
    let (mut awake_seq, mut last_active_us) = (0u32, clock::now_us());
    // The last quality frame's size (`TUNE_SHARP_SEND_MS`).
    let mut last_quality_bytes = 0u64;
    run.send_hz = send_hz;
    run.full_hz = full_hz;
    run.send_1x = send_1x;
    // 1 ms timer resolution for the session: Windows' default is 15.6 ms,
    // so the cap's "send the held frame in 1 ms" took 16 ms and frames went
    // at 29 fps instead of 60 (m5-test1). Per process on Windows 11.
    let _timer = FineTimer::new();
    if let Some(frame) = first.take().filter(|f| f.size == cap_size) {
        // Encoded now and kept as the last frame; the keyframe the viewer
        // asks for once it's ready resends it (pending_idr stays set).
        let arrival = clock::now_us();
        let input_seq = session.input_seq();
        let tex = match scaler.as_mut() {
            Some(s) => s.scale(&frame.texture)?.clone(),
            None => frame.texture.clone(),
        };
        enc.encode(&tex, arrival as i64, true, |data, key, _| {
            run.on_packet(session, arrival, input_seq, data, key)
        })?;
    }
    while session.connected()
        && run.error.is_none()
        && next_view.is_none()
        && !stop.load(Ordering::Relaxed)
        && !end.load(Ordering::Relaxed)
        && !notice::END.load(Ordering::Relaxed)
    {
        // Trial values (the scorecard and the photo test), as they come.
        let min_change =
            tuned(session, TUNE_REFINE_MIN_KB, REFINE_MIN_CHANGE as u64 / 1000) as usize * 1000;
        let sharp_big =
            tuned(session, TUNE_SHARP_BIG_KB, SHARP_BIG_FRAME as u64 / 1000) as usize * 1000;
        let first_sharp_after =
            tuned(session, TUNE_FIRST_SHARP_MS, FIRST_SHARP_AFTER_US / 1000) * 1000;
        // In use: input, or a big change on screen (automatic keep-awake;
        // see `gpuclock::AUTO_BIG_FRAME`).
        let seq_now = session.input_seq();
        if seq_now != awake_seq {
            awake_seq = seq_now;
            last_active_us = clock::now_us();
        }
        let awake_level = gpuclock::level_with(
            session.tuned(TUNE_GPU_AWAKE),
            session.tuned(TUNE_AWAKE_LEVEL),
            session.tuned(TUNE_AWAKE_IDLE_S),
            clock::now_us(),
            last_active_us,
        );
        if awake.as_ref().map_or(0, |a| a.level) != awake_level {
            awake = (awake_level > 0).then(|| gpuclock::Awake::start(awake_level));
        }
        if trials {
            if let Some(kind) = session.tuned(TUNE_PHOTOS).filter(|_| !photos_made) {
                photos_made = true;
                std::thread::spawn(move || photos::prepare(kind));
            }
            let asked = session.tuned(TUNE_REFERENCE);
            if asked.is_some() && asked != reference_seen && enc.has_last() && session.streaming() {
                reference_seen = asked;
                let now = clock::now_us();
                let input_seq = session.input_seq();
                run.in_quality = true;
                let r = enc.encode_last_quality(now as i64, REFERENCE_QP, |data, key, _| {
                    run.on_packet(session, now, input_seq, data, key)
                });
                run.in_quality = false;
                r?;
                last_sent = now;
            }
        }
        // A frame held by the frame-rate cap goes as soon as its turn
        // comes, so wait no longer than that.
        let wait_ms = match held {
            Some(_) => (min_gap.saturating_sub(clock::now_us().saturating_sub(last_sent)) / 1_000)
                .clamp(1, 5) as u32,
            None => 5,
        };
        cap.wait(wait_ms);
        // The running log (in-app host: if Glass is killed, its numbers so
        // far are still there; m4-test1).
        if let Some(log) = &log {
            let now = clock::now_us();
            if now >= next_log {
                next_log = now + slog::EVERY_US;
                log.write(&format!(
                    "{}\n{}",
                    crate::banner(),
                    host_report(session, &run, a, cap, t0, clip_here, sound.as_ref(), None)
                ));
            }
        }
        pending_idr |= session.take_keyframe_request();
        // A loss the viewer wants recovered without a keyframe (v20): the
        // encoder stops referring to the frames it lost, and the last
        // picture goes again at once, marked as the recovery point.
        if let Some(good) = session.take_lost_frames() {
            if !pending_idr && enc.invalidate_after(good as i64) && enc.has_last() {
                run.recovery_next = true;
                run.rfi_recoveries += 1;
                let now = clock::now_us();
                let input_seq = session.input_seq();
                enc.encode_last(now as i64, false, |data, key, _| {
                    run.on_packet(session, now, input_seq, data, key)
                })?;
                last_sent = now;
                // The lost frames may have held the quality frame: the
                // recovery refers to the picture before it, so a still
                // screen stays blurry unless it's sharpened again (m5-test53,
                // QUIETPC 4:4:4: change 5 stayed at 16 dB).
                last_change_us = now;
                refines_left = REFINE_PASSES;
                changed_bytes = changed_bytes.max(min_change);
            } else {
                run.rfi_keyframes += 1;
                pending_idr = true;
            }
        }
        // Rate control (M5): the viewer's limit, never above ours. FFmpeg's
        // NVENC makes a keyframe at every bitrate change (m5-test10: 68 IDRs
        // for 63 changes, each at the worst moment), so the first lever is
        // the frame rate: twice the viewer's refresh down to its refresh,
        // half the bitrate, no keyframe, nothing visible lost. Only if that
        // isn't enough, the bitrate, in coarse steps, at most one down a
        // second and one up per 5 s.
        if let Some(l) = session.take_video_rate() {
            limit = (l > 0).then_some((l as i64).min(ours));
        }
        {
            let now = clock::now_us();
            let use_bps = run.avg_bps as i64;
            let cur = if run.rate_now == 0 {
                ours
            } else {
                run.rate_now
            };
            let since = now.saturating_sub(last_step_us);
            // Down at once; back up only from the top of the bitrate steps,
            // with room to spare and 5 s calm (m5-test11: jumping from 60 fps
            // at ~10 Mbps straight back to the full rate at 80 overflowed the
            // link 18 times, and each loss cost a keyframe).
            let want_hz = match limit {
                Some(l) if use_bps > 0 && l < use_bps * 9 / 10 => low_hz,
                _ if send_hz == low_hz
                    && (cur < ours
                        || since < 5_000_000
                        || matches!(limit, Some(l) if l < use_bps * 2)) =>
                {
                    low_hz
                }
                _ => full_hz,
            };
            // The encoder's lever (above), checked against the average.
            let gap = |i: usize| 1e6 / load_steps[i] as f64;
            let avg = run.enc_avg_us;
            let load = tuned(session, TUNE_LOAD_PCT, 80) as f64 / 100.0;
            if avg > 0.0 {
                let over = load_level + 1 < load_steps.len() && avg > gap(load_level) * load;
                if !over {
                    load_over_since = None;
                } else if load_over_since.is_none() {
                    load_over_since = Some(now);
                }
                if over && load_over_since.is_some_and(|t| now.saturating_sub(t) >= 300_000) {
                    load_over_since = None;
                    load_level += 1;
                    load_changed_us = now;
                    run.load_lowered += 1;
                    let hz = load_steps[load_level];
                    run.load_lowest_hz = if run.load_lowest_hz == 0 {
                        hz
                    } else {
                        run.load_lowest_hz.min(hz)
                    };
                } else if load_level > 0
                    && avg < gap(load_level - 1) * 0.6
                    && now.saturating_sub(load_changed_us) >= 1_000_000
                {
                    load_level -= 1;
                    load_changed_us = now;
                }
            }
            let want_hz = want_hz.min(load_steps[load_level]);
            // The viewer's Rate menu (v19).
            let want_hz = session
                .frame_cap()
                .map_or(want_hz, |c| want_hz.min(c.max(1)));
            // send1x, also when it arrives after the start (the Mac viewer
            // sends a test's once connected).
            let one = session.tuned(glass_core::protocol::TUNE_SEND_REFRESH) == Some(1);
            run.send_1x |= one;
            let want_hz = if one { want_hz.min(low_hz) } else { want_hz };
            if want_hz != send_hz {
                send_hz = want_hz;
                min_gap = 900_000 / send_hz.max(1) as u64;
                run.fps_changes += 1;
                last_step_us = now;
                if send_hz == low_hz && full_hz != low_hz {
                    run.fps_lowered += 1;
                }
            }
            // At the viewer's refresh, what it still needs from the encoder:
            // down straight to the step under the limit, up one step at a
            // time, only with a quarter to spare.
            let step = match limit {
                _ if send_hz != low_hz => ours,
                None => step_up(cur, ours),
                Some(l) => {
                    let fits = bitrate_step(l, ours);
                    if fits < cur {
                        fits
                    } else {
                        step_up(cur, ours).min(bitrate_step(l * 4 / 5, ours).max(cur))
                    }
                }
            };
            let ok = if step < cur {
                since >= 1_000_000
            } else {
                since >= 2_000_000
            };
            if step != cur && ok {
                last_step_us = now;
                enc.set_bitrate(step);
                run.rate_changes += 1;
                run.rate_now = step;
                run.rate_lo = if run.rate_lo == 0 {
                    step
                } else {
                    run.rate_lo.min(step)
                };
            }
        }
        run.send_hz = send_hz;
        // Auto resolution, after the frame rate and bitrate: a smaller
        // size in the same shape when the viewer's limit can't carry this
        // one (the caller resizes the virtual display).
        if view.auto_res {
            let l = limit.unwrap_or(0) as f64;
            if let Some(r) = ladder.tick(clock::now_us(), l, view.full, send_hz) {
                next_view = Some((view.mode, chroma444, r));
                break;
            }
        }
        // Trial `scale` (Tune key 12): a scorecard session sent at 75 or
        // 50 % from the start, shrunk on the GPU, to measure its cost. The
        // caller starts the session part again at that rung.
        if trials && view.rung == 0 && !view.switchable {
            let r = session
                .tuned(glass_core::protocol::TUNE_SCALE)
                .and_then(|p| {
                    glass_core::resladder::RUNGS
                        .iter()
                        .position(|&x| x == p)
                        .filter(|&r| r > 0)
                });
            if let Some(r) = r {
                next_view = Some((view.mode, chroma444, r));
                break;
            }
        }
        // The viewer switched view (a virtual display at another size: the
        // caller makes it again) or colour (4:2:0 <-> 4:4:4).
        if let Some((mode, allow)) = session.take_mode_request() {
            let want = allow && can_444;
            if view.switchable && mode != view.mode {
                next_view = Some((mode, want, view.rung));
                break;
            }
            if want != chroma444 {
                match make(want) {
                    Ok(e) => {
                        enc = e;
                        chroma444 = want;
                        run.chroma444 = want;
                        run.encoder = format!(
                            "{}, then {} {}",
                            run.encoder,
                            enc.describe(),
                            if want { "4:4:4" } else { "4:2:0" }
                        );
                        session.send_stream_change(info(chroma444))?;
                        pending_idr = true;
                        println!(
                            "Viewer switched to {}.",
                            if want { "full colour (4:4:4)" } else { "4:2:0" }
                        );
                    }
                    Err(e) => println!("Couldn't switch colour: {e}"),
                }
            }
        }
        let now = clock::now_us();
        // The service's helper runs as SYSTEM on whichever desktop is
        // showing: nothing blocks it (the lock screen and UAC prompts are
        // what it's for).
        let polled = if a.desktops {
            None
        } else {
            watch.poll(now, 250_000)
        };
        if let Some(b) = polled {
            blocking.store(b.code(), Ordering::Relaxed);
            let _ = session.send_notice(b.code());
            if let Some(since) = blocked_since.take() {
                run.blocked_us += now - since;
            }
            match &b {
                blocker::Blocker::None => println!("Input works again."),
                blocker::Blocker::Elevated(name) => {
                    println!("Input blocked: {name} runs as administrator and is in front. Run host.cmd as administrator to control it.");
                    if !run.blocked_by.contains(name) {
                        run.blocked_by.push(name.clone());
                    }
                }
                blocker::Blocker::SecureDesktop => {
                    println!("Input blocked: a UAC prompt or the lock screen is showing (answer it on the PC).");
                    let s = "UAC prompt / lock screen".to_string();
                    if !run.blocked_by.contains(&s) {
                        run.blocked_by.push(s);
                    }
                }
            }
            if b != blocker::Blocker::None {
                blocked_since = Some(now);
            }
        }
        match pointer.poll() {
            cursor::Change::Shape(s) => {
                let _ = session.send_cursor(&CursorShape {
                    serial: run.frame_id,
                    width: s.width,
                    height: s.height,
                    hot_x: s.hot_x,
                    hot_y: s.hot_y,
                    rgba: &s.rgba,
                });
                let _ = session.send_cursor_visible(true, false);
            }
            cursor::Change::Visible { visible, captured } => {
                let _ = session.send_cursor_visible(visible, captured);
            }
            cursor::Change::None => {}
        }
        let mut got = false;
        // The first frame after stillness, sent sharp (see the constant).
        // Default 5 since m5-test150 (QUIETPC with tray meters, the user:
        // "Sharp at once"); 0 turns it off.
        let still_area = Some(
            session
                .tuned(TUNE_STILL_AREA)
                .unwrap_or(STILL_AREA_PERMILLE),
        )
        .filter(|&p| p > 0);
        let still_from = if still_area.is_some() {
            last_big_change_us
        } else {
            last_change_us
        };
        let mut big_seen = false;
        let mut first_sharp = still_from > 0
            && clock::now_us().saturating_sub(still_from) >= first_sharp_after
            && enc.is_direct();
        let mut sent_sharp = false;
        cap.note_input(session.input_seq());
        while let Some(frame) = cap.next_frame()? {
            let arrival = clock::now_us();
            if frame.size != cap_size {
                run.skipped += 1;
                run.wrong_size = frame.size;
                run.wrong_shown = cap.shown_size();
                // The capture now has another size (it follows the screen),
                // or frames stay another size for 1 s: this session part
                // starts again at the capture's size (the caller keeps the
                // capture), rather than a frozen picture (m5-test74/76).
                if wrong_size_since == 0 {
                    wrong_size_since = arrival;
                }
                if cap.size() != cap_size || arrival.saturating_sub(wrong_size_since) > 1_000_000 {
                    run.recaptures += 1;
                    next_view = Some((view.mode, chroma444, view.rung));
                    break;
                }
                continue;
            }
            wrong_size_since = 0;
            got = true;
            // The GPU keep-awake: a frame that changed enough of the screen
            // is use (m5-test145); without changed rectangles, by encoded
            // size below.
            let change = cap.last_change();
            let area_rule = change.map(|c| {
                run.changes.note(&c, frame.size);
                let permille = session
                    .tuned(TUNE_AWAKE_AREA)
                    .unwrap_or(gpuclock::AUTO_AREA_PERMILLE);
                (permille > 0)
                    .then(|| glass_core::screenchange::counts_as_use(&c, frame.size, permille))
            });
            let area_rule = area_rule.flatten();
            // A change worth a new picture (`TUNE_STILL_AREA`): without
            // rectangles, or with the setting off, every one is.
            let big_this = match (change, still_area) {
                (Some(c), Some(p)) => glass_core::screenchange::counts_as_use(&c, frame.size, p),
                _ => true,
            };
            big_seen |= big_this;
            if area_rule == Some(true) {
                last_active_us = arrival;
                run.changes.used += 1;
            }
            arrivals[arrival_i % arrivals.len()] = arrival;
            arrival_i += 1;
            run.intervals.tick(arrival);
            run.note_capture(arrival, frame.ts_us);
            let tex = match scaler.as_mut() {
                Some(s) => s.scale(&frame.texture)?.clone(),
                None => frame.texture.clone(),
            };
            // At most one frame per refresh of the viewer's screen (M5's
            // first step, m4b-test2): a 60 Hz Mac sent 165 fps fell behind,
            // showed 37 fps and lost frames to a full queue. The newest is
            // kept and goes when its turn comes.
            if !pending_idr && arrival.saturating_sub(last_sent) < min_gap {
                enc.keep(&tex);
                held = Some(frame.ts_us);
                run.capped += 1;
                continue;
            }
            held = None;
            last_sent = slot(last_sent, arrival, send_hz, pace(&*session));
            let idr = std::mem::take(&mut pending_idr);
            let input_seq = session.input_seq();
            sent_sharp = false;
            let mut frame_bytes = 0usize;
            let enc_at = clock::now_us();
            enc.encode(&tex, arrival as i64, idr, |data, key, _| {
                // Real changes count. A keyframe the viewer asked for isn't
                // new content, but it wipes out the last quality frame, so
                // it earns a new one (m5-test46).
                if !key {
                    changed_bytes += data.len();
                    frame_bytes += data.len();
                    if data.len() >= REFINE_BIG_FRAME {
                        changed_bytes = changed_bytes.max(min_change);
                    }
                } else if idr {
                    changed_bytes = changed_bytes.max(min_change);
                }
                run.on_packet(session, arrival, input_seq, data, key)
            })?;
            let awake_big = session
                .tuned(TUNE_AWAKE_BIG_KB)
                .map_or(gpuclock::AUTO_BIG_FRAME, |kb| kb as usize * 1000);
            if area_rule.is_none() && frame_bytes >= awake_big {
                last_active_us = arrival;
            }
            if let Some((gpu, nv)) = enc.split() {
                run.enc_before.push(enc_at.saturating_sub(arrival) as u32);
                run.enc_gpu.push(gpu);
                run.enc_nvenc.push(nv);
            }
            // A new still picture: its quality frame right behind it, not
            // after the wait, so the blur is on screen a refresh at most.
            // (Encoding the new frame itself at that quality showed the
            // picture before on the viewer in 4 of 6 changes, m5-test49's
            // first try, though the stream decoded right elsewhere; the
            // quality frame's own path has been reliable throughout.)
            // A small change (a tray meter) doesn't spend it: the next
            // big one, the photo, goes sharp.
            let was_first = first_sharp && big_this;
            if was_first {
                first_sharp = false;
            }
            if was_first {
                big_window_until = arrival + SHARP_BIG_WINDOW_US;
                big_sent = false;
            }
            let big = sharp_big > 0
                && !was_first
                && !big_sent
                && arrival < big_window_until
                && frame_bytes >= sharp_big;
            if big {
                big_sent = true;
            }
            if (was_first || big) && enc.has_last() {
                let qp = tuned(
                    session,
                    TUNE_STILL_QP,
                    glass_core::ratecontrol::still_qp_timed(
                        limit.unwrap_or(0),
                        last_quality_bytes,
                        session.tuned(TUNE_SHARP_SEND_MS),
                    ) as u64,
                ) as u32;
                let now = clock::now_us();
                run.in_quality = true;
                let mut qbytes = 0u64;
                let r = enc.encode_last_quality(now as i64, qp, |data, key, _| {
                    qbytes += data.len() as u64;
                    run.on_packet(session, now, input_seq, data, key)
                });
                run.in_quality = false;
                r?;
                last_quality_bytes = qbytes;
                run.first_sharp += 1;
                sent_sharp = true;
            }
        }
        if got {
            last_change_us = clock::now_us();
            if big_seen {
                last_big_change_us = last_change_us;
            }
            // Sent sharp already (the last frame was): no correction.
            refines_left = if sent_sharp { 0 } else { REFINE_PASSES };
            if sent_sharp {
                changed_bytes = 0;
            }
        }
        if !got
            && held.is_none()
            && !pending_idr
            && refines_left > 0
            && changed_bytes >= min_change
            && session.streaming()
            && enc.has_last()
        {
            let now = clock::now_us();
            // Typing holds it back (each keystroke's frame mustn't wait
            // behind a big one); a click or a wheel step doesn't: it asks
            // for new content (m5-test49: scrolling through photos, each
            // waited 300 ms after the last wheel step, against StarDesk's
            // sharp at once).
            let last_input_us = session.last_key_us();
            let mut after = tuned(session, TUNE_REFINE_AFTER_MS, REFINE_AFTER_US / 1000) * 1000;
            let video_wait = tuned(session, TUNE_VIDEO_WAIT_MS, 0) * 1000;
            if video_wait > 0
                && arrivals
                    .iter()
                    .filter(|&&a| a > 0 && last_change_us.saturating_sub(a) <= MOTION_WINDOW_US)
                    .count()
                    >= MOTION_FRAMES
            {
                after = after.max(video_wait);
            }
            let after_input = tuned(
                session,
                TUNE_REFINE_AFTER_INPUT_MS,
                REFINE_AFTER_INPUT_US / 1000,
            ) * 1000;
            if now.saturating_sub(last_change_us) >= after
                && now.saturating_sub(last_input_us) >= after_input
                && now.saturating_sub(last_refine_us) >= REFINE_EVERY_US
            {
                refines_left -= 1;
                changed_bytes = 0;
                last_refine_us = now;
                last_sent = now;
                run.refines += 1;
                let input_seq = session.input_seq();
                let mut bytes = 0;
                // One keyframe of the still picture (the encoder's buffer
                // lets it be as big as it needs).
                let qp = tuned(
                    session,
                    TUNE_STILL_QP,
                    glass_core::ratecontrol::still_qp_timed(
                        limit.unwrap_or(0),
                        last_quality_bytes,
                        session.tuned(TUNE_SHARP_SEND_MS),
                    ) as u64,
                ) as u32;
                run.in_quality = true;
                let r = enc.encode_last_quality(now as i64, qp, |data, key, _| {
                    bytes += data.len();
                    run.on_packet(session, now, input_seq, data, key)
                });
                run.in_quality = false;
                r?;
                run.refine_encode
                    .push(clock::now_us().saturating_sub(now) as u32);
                run.refine_bytes += bytes as u64;
                last_quality_bytes = bytes as u64;
            }
        }
        if held.is_some() && clock::now_us().saturating_sub(last_sent) >= min_gap {
            held = None;
            let now = clock::now_us();
            last_sent = slot(last_sent, now, send_hz, pace(&*session));
            run.capped = run.capped.saturating_sub(1); // it went after all
            let idr = std::mem::take(&mut pending_idr);
            let input_seq = session.input_seq();
            enc.encode_last(now as i64, idr, |data, key, _| {
                // A held frame is a real change too (it wasn't counted, so a
                // change the frame-rate cap held back never earned a quality
                // frame: m5-test45, QUIETPC at 55 fps, one change a run at
                // ~450 ms).
                if !key {
                    changed_bytes += data.len();
                    if data.len() >= REFINE_BIG_FRAME {
                        changed_bytes = changed_bytes.max(min_change);
                    }
                }
                run.on_packet(session, now, input_seq, data, key)
            })?;
            // A held frame is a change: the wait before the quality frame
            // starts from when it went.
            last_change_us = now;
            refines_left = REFINE_PASSES;
        }
        if !got && pending_idr && session.streaming() && enc.has_last() {
            // Idle screen: resend the last frame as an IDR so the viewer recovers.
            let now = clock::now_us();
            pending_idr = false;
            run.idle_idrs += 1;
            let input_seq = session.input_seq();
            enc.encode_last_idr(now as i64, |data, key, _| {
                run.on_packet(session, now, input_seq, data, key)
            })?;
            // A keyframe wipes out the quality frame (a correction on top of
            // the picture before), and a still screen then stayed blurry:
            // m5-test46, QUIETPC, a frame lost, 3 of 6 changes never sharp.
            // It's a change worth sharpening again.
            last_change_us = now;
            refines_left = REFINE_PASSES;
            changed_bytes = changed_bytes.max(min_change);
        }
    }
    if let Some(s) = &scaler {
        run.encoder.push_str(&format!(" | {}", s.line()));
    } else if !scale_note.is_empty() {
        run.encoder.push_str(&format!(" | {scale_note}"));
    }
    let r = host_report(
        session,
        &run,
        a,
        cap,
        t0,
        clip_here,
        sound.as_ref(),
        Some(
            &run.error
                .clone()
                .or_else(|| session.end_reason())
                .unwrap_or_else(|| "viewer left".into()),
        ),
    );
    if let Some(log) = &log {
        log.write(&format!(
            "{}
{r}",
            crate::banner()
        ));
    }
    if let Some(since) = blocked_since {
        run.blocked_us += clock::now_us() - since;
    }
    *frame_id = run.frame_id;
    Ok((r, run.blocked_by, run.blocked_us, next_view))
}

/// A session's results so far: at the end (`ended`: why), or for the
/// running log while it's on.
#[allow(clippy::too_many_arguments)]
fn host_report<V: ViewerLink>(
    session: &V,
    run: &HostRun,
    a: &Args,
    cap: &capture::Capture,
    t0: u64,
    clip_here: bool,
    sound: Option<&sound::Capture>,
    ended: Option<&str>,
) -> String {
    let secs = (clock::now_us() - t0) as f64 / 1e6;
    let mut r = String::new();
    match ended {
        Some(why) => {
            let _ = writeln!(
                r,
                "Session with {} ended after {:.1} s ({why})",
                session.peer(),
                secs
            );
        }
        None => {
            let _ = writeln!(
                r,
                "Session with {}, still on after {:.1} s (written every 10 s)",
                session.peer(),
                secs
            );
        }
    }
    if let Some(c) = session.counters() {
        let _ = writeln!(
            r,
            "  frames sent {} ({:.1} fps), IDRs {} (idle re-sends {}), viewer keyframe requests {}, not sent (viewer not ready) {}, skipped {}{} | still-picture quality frames {} ({:.0} KB), new pictures sent sharp {} | encoders: {}",
            c.frames_sent,
            c.frames_sent as f64 / secs,
            run.idrs,
            run.idle_idrs,
            c.keyframe_requests,
            run.not_sent,
            run.skipped,
            match run.recaptures {
                0 => String::new(),
                n => format!(
                    " (another size, {}x{}, Windows said {}: started again at it {n} times)",
                    run.wrong_size.0,
                    run.wrong_size.1,
                    run.wrong_shown
                        .map_or("?".into(), |(a, b)| format!("{a}x{b}"))
                ),
            },
            run.refines,
            run.refine_bytes as f64 / 1024.0,
            run.first_sharp,
            run.encoder
        );
        if let Some(m) = run.moments_line() {
            let _ = writeln!(r, "{m}");
        }
        let _ = writeln!(
            r,
            "  rate control (M5): bitrate {} | {} changes{} | frame rate lowered to the viewer's refresh {} times",
            if run.rate_changes == 0 || run.rate_now == (a.mbps as i64 * 1_000_000) {
                format!(
                    "{:.0} Mbps (no limit from the viewer)",
                    (a.mbps as i64 * 1_000_000) as f64 / 1e6
                )
            } else {
                format!(
                    "{:.1} Mbps now, the viewer's limit",
                    run.rate_now as f64 / 1e6
                )
            },
            run.rate_changes,
            if run.rate_lo > 0 && run.rate_lo < (a.mbps as i64 * 1_000_000) {
                format!(", lowest {:.1} Mbps", run.rate_lo as f64 / 1e6)
            } else {
                String::new()
            },
            run.fps_lowered
        );
        if run.send_hz > 0 {
            let _ = writeln!(
                r,
                "  frame rate (M5): at most {} fps, {} | {} frames held back (a newer one went instead) | lowered for the encoder's load {} times{}",
                run.full_hz.max(run.send_hz),
                if run.send_1x {
                    "the viewer's refresh (send1x=1)"
                } else {
                    "twice the viewer's screen"
                },
                run.capped,
                run.load_lowered,
                if run.load_lowest_hz > 0 {
                    format!(", lowest {} fps", run.load_lowest_hz)
                } else {
                    String::new()
                }
            );
        }
        let _ = writeln!(
            r,
            "  bitrate {:.1} Mbps avg | {} packets",
            c.bytes_sent as f64 * 8.0 / secs / 1e6,
            c.packets_sent
        );
        let _ = writeln!(
            r,
            "  FEC (M4): {} parity packets ({:.1}% of packets) | the viewer's latest reported loss {:.2}% | NACKs answered {} ({} packets resent)",
            c.parity_packets,
            c.parity_packets as f64 * 100.0 / c.packets_sent.max(1) as f64,
            c.loss_ppm as f64 / 1e4,
            c.nacks,
            c.packets_resent
        );
        let _ = writeln!(
            r,
            "  network (M4): video marked for Wi-Fi priority: {} | keep-awakes sent {}",
            qos_word(c.qos),
            c.keepalives
        );
        let _ = writeln!(
            r,
            "  pacing (M5): {} frames spread over {:.1} ms on average (longest {:.1} ms) | {} sent at once for a newer frame",
            c.paced_frames,
            c.pace_us_total as f64 / c.paced_frames.max(1) as f64 / 1e3,
            c.pace_us_max as f64 / 1e3,
            c.hurried_frames
        );
        let _ = writeln!(r, "  {}", run.wifi.line());
        if let Some(snd) = sound {
            let _ = writeln!(
                r,
                "  {} | {} sent, {} resent for the viewer",
                snd.line(),
                c.audio_frames,
                c.audio_resent
            );
        }
    } else {
        let _ = writeln!(
            r,
            "  frames encoded {} ({:.1} fps), IDRs {} (idle re-sends {}), skipped {} | still-picture quality frames {} ({:.0} KB), new pictures sent sharp {} | encoders: {}",
            run.frame_id.wrapping_sub(run.first_frame_id),
            run.frame_id.wrapping_sub(run.first_frame_id) as f64 / secs,
            run.idrs,
            run.idle_idrs,
            run.skipped,
            run.refines,
            run.refine_bytes as f64 / 1024.0,
            run.first_sharp,
            run.encoder
        );
    }
    if run.rfi_recoveries + run.rfi_keyframes > 0 {
        let _ = writeln!(
            r,
            "  losses the viewer reported: {} recovered without a keyframe (reference invalidation), {} needed one",
            run.rfi_recoveries, run.rfi_keyframes
        );
    }
    let _ = writeln!(r, "{}", fmt_line("encode", &run.encode.summary()));
    for (name, ring) in [
        ("  in 4:4:4", &run.encode_444),
        ("  in 4:2:0", &run.encode_420),
        ("  quality frames", &run.refine_encode),
        ("  before encoder", &run.enc_before),
        ("  wait for GPU", &run.enc_gpu),
        ("  NVENC", &run.enc_nvenc),
    ] {
        if ring.summary().total > 0 {
            let _ = writeln!(r, "{}", fmt_line(name, &ring.summary()));
        }
    }
    let _ = writeln!(r, "{}", fmt_line("send (packetise)", &run.send.summary()));
    if let Some(g) = &run.gpu {
        let _ = writeln!(r, "{}", g.line());
    }
    let _ = writeln!(
        r,
        "{}",
        fmt_line("capture interval", &run.intervals.intervals.summary())
    );
    let _ = writeln!(r, "{}", size_line(&run.size.summary()));
    if let Some(l) = run.changes.line(secs) {
        let _ = writeln!(r, "{l}");
    }
    if clip_here {
        if let Some(s) = session.clip_session() {
            let _ = writeln!(
                r,
                "  clipboard: {}",
                clip::summary(&s.clip_progress(), "viewer")
            );
        }
    } else if !a.clipboard {
        let _ = writeln!(r, "  clipboard: off");
    }
    if a.desktops {
        let _ = writeln!(
            r,
            "  desktop switches (lock screen, sign-in, UAC) followed: {}",
            cap.desktop_switches()
        );
    }
    r
}
