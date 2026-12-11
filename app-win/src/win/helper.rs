//! The Glass service's helpers (ADR 0017). The service (the broker) keeps the
//! viewer's connection; these do the work in the session on the PC's screen
//! and talk to it over pipes (`pipe.rs`, messages in core `media_link`).
//!
//! - `screen` (`glass-cli agent`, SYSTEM): capture, encoding, input, the
//!   pointer, resolution matching. The same session code as the in-app host
//!   (`media_session`), with the broker standing in for the viewer.
//! - `clipboard` (`glass-cli clip-agent`, the signed-in user): the clipboard
//!   link and its thread, exactly as in Glass.exe. The broker passes its
//!   messages to and from the viewer.

use super::*;
use glass_core::media_link::{
    read_message, write_message, ToBroker, ToHelper, CLIP_TO_HELPER, SOUND_MODE, SOUND_OFF,
    SOUND_ON,
};
use glass_core::net::{InputSink, ViewerHello};
use std::fs::File;
use std::sync::atomic::{AtomicBool, AtomicU32};
use std::sync::Mutex;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Trial values by key (an array over 32 has no `Default`).
struct Tune([Option<u32>; glass_core::protocol::TUNE_KEYS as usize]);

impl Default for Tune {
    fn default() -> Self {
        Tune([None; glass_core::protocol::TUNE_KEYS as usize])
    }
}

impl std::ops::Deref for Tune {
    type Target = [Option<u32>; glass_core::protocol::TUNE_KEYS as usize];
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for Tune {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// What the broker last said (filled by the pipe's reader thread).
#[derive(Default)]
struct FromBroker {
    /// A viewer to start for, not yet taken.
    start: Mutex<Option<(ViewerHello, String)>>,
    /// Bumped by every Start: a session ends when a newer one comes.
    gen: AtomicU32,
    stopped: AtomicBool,
    gone: AtomicBool,
    keyframe: AtomicBool,
    mode: Mutex<Option<(u8, bool)>>,
    /// The viewer's video limit, bits/s + 1 (0 = nothing new), M5.
    video_rate: std::sync::atomic::AtomicU64,
    /// A scorecard session's trial values (`TUNE_*`), by key.
    tune: Mutex<Tune>,
    /// When the viewer last pressed or let go of a key (µs; 0 never).
    last_key_us: std::sync::atomic::AtomicU64,
    /// The viewer's frame-rate cap, hz + 1 (0 none).
    frame_cap: AtomicU32,
    /// `LostFrames`: the viewer's last good capture time + 1 (0 none).
    lost_good: std::sync::atomic::AtomicU64,
    /// `Pace`: the viewer's refresh period (ns, 0 unknown), shift to apply.
    pace_period_ns: AtomicU32,
    pace_shift_us: std::sync::atomic::AtomicI32,
    input_seq: AtomicU32,
    sink: Mutex<Option<InputSink>>,
}

fn read_broker(mut rx: File, st: Arc<FromBroker>) {
    let mut buf = Vec::new();
    while let Ok(kind) = read_message(&mut rx, &mut buf) {
        match ToHelper::decode(kind, &buf) {
            Some(ToHelper::Start { hello, peer }) => {
                *lock(&st.start) = Some((hello, peer));
                st.gen.fetch_add(1, Ordering::SeqCst);
            }
            Some(ToHelper::Stop) => st.stopped.store(true, Ordering::SeqCst),
            Some(ToHelper::Keyframe) => st.keyframe.store(true, Ordering::Relaxed),
            Some(ToHelper::SetMode { mode, allow_444 }) => {
                *lock(&st.mode) = Some((mode, allow_444))
            }
            Some(ToHelper::InputSeq(s)) => st.input_seq.store(s, Ordering::Relaxed),
            Some(ToHelper::Bitrate(b)) => st.video_rate.store(b as u64 + 1, Ordering::Relaxed),
            Some(ToHelper::FrameCap(hz)) => st.frame_cap.store(hz as u32 + 1, Ordering::Relaxed),
            Some(ToHelper::LostFrames(t)) => {
                st.lost_good.store(t.saturating_add(1), Ordering::Relaxed)
            }
            Some(ToHelper::Pace {
                period_ns,
                shift_us,
            }) => {
                st.pace_period_ns.store(period_ns, Ordering::Relaxed);
                st.pace_shift_us.fetch_add(shift_us, Ordering::Relaxed);
            }
            Some(ToHelper::Tune { key, value }) => {
                if let Some(t) = lock(&st.tune).get_mut(key as usize) {
                    *t = Some(value);
                }
            }
            Some(ToHelper::Input(a)) => {
                if a.is_typing() {
                    st.last_key_us
                        .store(glass_core::clock::now_us(), Ordering::Relaxed);
                }
                if let Some(sink) = lock(&st.sink).as_mut() {
                    sink(a);
                }
            }
            None => {}
        }
    }
    st.gone.store(true, Ordering::SeqCst);
}

/// The broker, standing in for the viewer (`ViewerLink`).
struct PipeViewer {
    st: Arc<FromBroker>,
    tx: File,
    buf: Vec<u8>,
    hello: ViewerHello,
    peer: String,
    gen: u32,
}

impl PipeViewer {
    fn send(&mut self, m: ToBroker) -> std::io::Result<()> {
        m.encode(&mut self.buf);
        write_message(&mut self.tx, &self.buf)
    }
}

impl ViewerLink for PipeViewer {
    fn viewer(&self) -> ViewerHello {
        self.hello
    }
    fn connected(&self) -> bool {
        !self.st.gone.load(Ordering::SeqCst)
            && !self.st.stopped.load(Ordering::SeqCst)
            && self.st.gen.load(Ordering::SeqCst) == self.gen
    }
    fn streaming(&self) -> bool {
        true // the broker holds frames the viewer isn't ready for
    }
    fn take_keyframe_request(&self) -> bool {
        self.st.keyframe.swap(false, Ordering::Relaxed)
    }
    fn take_mode_request(&self) -> Option<(u8, bool)> {
        lock(&self.st.mode).take()
    }
    fn take_video_rate(&self) -> Option<u32> {
        match self.st.video_rate.swap(0, Ordering::Relaxed) {
            0 => None,
            v => Some((v - 1) as u32),
        }
    }
    fn tuned(&self, key: u8) -> Option<u32> {
        lock(&self.st.tune).get(key as usize).copied().flatten()
    }
    fn last_key_us(&self) -> u64 {
        self.st.last_key_us.load(Ordering::Relaxed)
    }
    fn frame_cap(&self) -> Option<u32> {
        match self.st.frame_cap.load(Ordering::Relaxed) {
            0 | 1 => None,
            v => Some(v - 1),
        }
    }
    fn pace_period_ns(&self) -> Option<u32> {
        Some(self.st.pace_period_ns.load(Ordering::Relaxed)).filter(|&p| p > 0)
    }
    fn take_pace_shift(&self) -> i32 {
        self.st.pace_shift_us.swap(0, Ordering::Relaxed)
    }
    fn take_lost_frames(&self) -> Option<u64> {
        match self.st.lost_good.swap(0, Ordering::Relaxed) {
            0 => None,
            v => Some(v - 1),
        }
    }
    fn send_stream_change(&mut self, info: StreamInfo) -> std::io::Result<()> {
        self.send(ToBroker::StreamChange(info))
    }
    fn input_seq(&self) -> u32 {
        self.st.input_seq.load(Ordering::Relaxed)
    }
    fn send_frame(&mut self, f: &OutFrame, data: &[u8]) -> std::io::Result<bool> {
        self.send(ToBroker::Frame {
            key: f.flags & FLAG_IDR != 0,
            recovery: f.flags & glass_core::protocol::FLAG_RECOVERY != 0,
            capture_us: f.capture_ts_us,
            encode_us: f.encode_us,
            input_seq: f.input_seq,
            data,
        })?;
        Ok(true)
    }
    fn send_cursor(&mut self, s: &CursorShape) -> std::io::Result<()> {
        self.send(ToBroker::Cursor(*s))
    }
    fn send_cursor_visible(&mut self, visible: bool, captured: bool) -> std::io::Result<()> {
        self.send(ToBroker::CursorVisible(visible, captured))
    }
    fn send_notice(&mut self, code: u8) -> std::io::Result<()> {
        self.send(ToBroker::Notice(code))
    }
    fn peer(&self) -> String {
        self.peer
            .split_once('\t')
            .map_or(self.peer.clone(), |(a, _)| a.to_string())
    }
    fn peer_name(&self) -> String {
        self.peer
            .split_once('\t')
            .map_or(String::new(), |(_, n)| n.to_string())
    }
    fn counters(&self) -> Option<glass_core::net::HostCounters> {
        None // the broker has them
    }
    fn clip_session(&self) -> Option<&HostSession> {
        None // the clipboard helper does it, as the user
    }
    fn announce_stream(&self) -> bool {
        true
    }
}

/// `glass-cli agent [--pipes NAME]`: the screen helper.
pub fn screen(args: &[String]) -> Res<()> {
    let a = parse(args)?;
    super::notice::IN_SERVICE.store(true, Ordering::Relaxed);
    d3d::init_process();
    let monitors = capture::monitors()?;
    let mon = monitors
        .get(a.monitor)
        .ok_or_else(|| format!("no monitor {}", a.monitor))?
        .clone();
    let gpu = d3d::Gpu::new_nvidia()?;
    let link = pipe::connect(&format!("{}-screen", a.pipes), 60_000)?;
    let st = Arc::new(FromBroker::default());
    let (rx, s2) = (link.rx, st.clone());
    std::thread::Builder::new()
        .name("glass-broker-in".into())
        .spawn(move || read_broker(rx, s2))?;
    let mut out = PipeViewer {
        st: st.clone(),
        tx: link.tx,
        buf: Vec::with_capacity(1 << 20),
        hello: ViewerHello::default(),
        peer: String::new(),
        gen: 0,
    };
    let never = std::sync::atomic::AtomicBool::new(false);
    let mut mon = mon;
    loop {
        // What's on screen now, for the broker's Welcome. Found afresh each
        // time: a session's virtual display rearranges the screens.
        if let Some(m) = capture::monitors()?
            .into_iter()
            .find(|m| m.name == mon.name)
            .or_else(|| capture::monitors().ok()?.into_iter().find(|m| m.primary))
        {
            mon = m;
        }
        let mut cap = super::capture_again(&gpu, &mon, a.desktops)?;
        let (w, h) = cap.size();
        out.send(ToBroker::Display {
            width: w as u16,
            height: h as u16,
            fps: mon.refresh_hz as u16,
        })?;
        // Wait for a viewer.
        let (hello, peer) = loop {
            if st.gone.load(Ordering::SeqCst) {
                return Ok(()); // the service is gone (or restarting us)
            }
            if let Some(s) = lock(&st.start).take() {
                break s;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        st.stopped.store(false, Ordering::SeqCst);
        out.hello = hello;
        out.peer = peer;
        out.gen = st.gen.load(Ordering::SeqCst);
        let blocked = Arc::new(AtomicU64::new(0));
        let blocking = Arc::new(AtomicU8::new(0));
        let remap = Arc::new(Mutex::new(None));
        *lock(&st.sink) = Some(input_sink(
            &mon,
            a.desktops,
            blocked.clone(),
            blocking.clone(),
            remap.clone(),
        ));
        let body = media_session(
            &gpu,
            &mon,
            &a,
            &mut cap,
            &mut out,
            &remap,
            &blocking,
            &blocked,
            &never,
            &never,
            &|l| println!("{l}"),
        );
        *lock(&st.sink) = None;
        // A helper killed mid-session (a session switch) couldn't put the
        // screen back, and the one after it didn't change it: whoever ends
        // the session puts it back.
        if a.match_res && display::current(&mon.name) != display::saved(&mon.name) {
            display::restore(&mon.name);
        }
        match body {
            Ok(report) => {
                let _ = out.send(ToBroker::Report(&report));
            }
            Err(e) => {
                let _ = out.send(ToBroker::Report(&format!("  screen helper stopped: {e}\n")));
                return Err(e);
            }
        }
    }
}

/// The sound's way to the service: frames over the clipboard pipe.
struct PipeSound {
    tx: Arc<Mutex<File>>,
    /// The frame being written (reused).
    buf: Mutex<(Vec<u8>, Vec<u8>)>,
    ok: Arc<AtomicBool>,
    /// The viewer's sound mode, from the broker (`SOUND_MODE`, v21).
    mode: Arc<std::sync::atomic::AtomicU8>,
}

impl super::sound::Sink for PipeSound {
    fn send(&self, pcm: &[f32], capture_ts_us: u64) -> bool {
        let mut g = lock(&self.buf);
        let (bytes, out) = &mut *g;
        bytes.clear();
        for v in pcm {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        ToBroker::Sound {
            capture_us: capture_ts_us,
            pcm: bytes,
        }
        .encode(out);
        let ok = write_message(&mut *lock(&self.tx), out).is_ok();
        if !ok {
            self.ok.store(false, Ordering::Relaxed);
        }
        ok
    }
    fn connected(&self) -> bool {
        self.ok.load(Ordering::Relaxed)
    }
    fn mode(&self) -> u8 {
        self.mode.load(Ordering::Relaxed) & !(super::sound::PRIO_BIT | super::sound::TONE_BIT)
    }
    fn priority(&self) -> bool {
        self.mode.load(Ordering::Relaxed) & super::sound::PRIO_BIT != 0
    }
    fn tone(&self) -> bool {
        self.mode.load(Ordering::Relaxed) & super::sound::TONE_BIT != 0
    }
}

/// `glass-cli clip-agent [--pipes NAME]`: the clipboard helper, as the
/// signed-in user. It also captures the sound during a session (M4b step
/// 4): Windows plays it in this session, which the service can't hear.
pub fn clipboard(args: &[String]) -> Res<()> {
    let a = parse(args)?;
    let link = pipe::connect(&format!("{}-clip", a.pipes), 60_000)?;
    let tx = Arc::new(Mutex::new(link.tx));
    let t2 = tx.clone();
    let writer: glass_core::clipboard::FrameWriter = Box::new(move |f: &[u8]| {
        let mut out = Vec::with_capacity(f.len() + 8);
        ToBroker::ClipFrame(f).encode(&mut out);
        write_message(&mut *lock(&t2), &out).is_ok()
    });
    let clip_link = Arc::new(glass_core::clipboard::ClipLink::new(Some(writer)));
    clip_link.set_file_dir(Some(clip::file_dir(false, "host")));
    let _sync = clip::ClipSync::start(clip_link.clone(), false);
    // Its results line, for the broker's report.
    let (l2, t3) = (clip_link.clone(), tx.clone());
    std::thread::spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
        let line = clip::summary(&l2.progress(), "viewer");
        let mut out = Vec::new();
        ToBroker::ClipSummary(&line).encode(&mut out);
        if write_message(&mut *lock(&t3), &out).is_err() {
            return;
        }
    });
    let ok = Arc::new(AtomicBool::new(true));
    let mode = Arc::new(std::sync::atomic::AtomicU8::new(0));
    let mut sound: Option<super::sound::Capture> = None;
    let sound_line = |c: &super::sound::Capture| {
        let mut out = Vec::new();
        ToBroker::SoundSummary(&c.line()).encode(&mut out);
        let _ = write_message(&mut *lock(&tx), &out);
    };
    let mut rx = link.rx;
    let mut buf = Vec::new();
    while let Ok(kind) = read_message(&mut rx, &mut buf) {
        match kind {
            CLIP_TO_HELPER => {
                if let Ok((m, _)) = glass_core::protocol::Message::decode(&buf) {
                    clip_link.on_message(&m);
                }
            }
            SOUND_ON => {
                // Already on (a session without its SOUND_OFF, or the
                // service's second ask as this helper connected mid-session):
                // speakers back first, then again.
                if let Some(mut c) = sound.take() {
                    c.finish();
                }
                // To the viewer, in the "Pro Audio" class (the default) until
                // the broker says otherwise.
                mode.store(
                    glass_core::protocol::SOUND_MODE_VIEWER | super::sound::PRIO_BIT,
                    Ordering::Relaxed,
                );
                sound = Some(super::sound::Capture::start(
                    PipeSound {
                        tx: tx.clone(),
                        buf: Mutex::new((Vec::new(), Vec::new())),
                        ok: ok.clone(),
                        mode: mode.clone(),
                    },
                    true,
                ));
            }
            SOUND_MODE => {
                if let Some(&m) = buf.first() {
                    mode.store(m, Ordering::Relaxed);
                }
            }
            SOUND_OFF => {
                if let Some(mut c) = sound.take() {
                    c.finish(); // speakers back, then the final counts
                    sound_line(&c);
                }
            }
            _ => {}
        }
    }
    Ok(()) // the service is gone
}
