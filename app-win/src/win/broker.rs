//! The Glass service's broker (ADR 0017): it keeps the viewer's connection
//! (listener, pairing, TLS and UDP session, network listing) and never
//! restarts for a Windows session switch. The work is done by helpers in
//! the session on screen (`helper.rs`), over pipes:
//! - the **screen helper** sends encoded frames, the pointer and notices,
//!   and gets the viewer's input and requests;
//! - the **clipboard helper**, running as the signed-in user, gets the
//!   viewer's clipboard messages and sends its own, passed through
//!   unchanged.
//!
//! When the screen helper changes mid-session (the user signed in, Remote
//! Desktop took over or gave the screen back), the new one gets Start
//! again and its first frame is a keyframe: the viewer sees a short pause,
//! not a disconnect.

use super::*;
use glass_core::media_link::{
    encode_clip_to_helper, read_message, write_message, ToBroker, ToHelper,
};
use std::fs::File;
use std::sync::mpsc;
use std::sync::Mutex;
use std::time::Duration;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the helpers sent, for the broker's loop. Frames keep the buffer
/// they were read into (`at`: where the picture starts), and the buffer goes
/// back to `POOL` afterwards: no allocation per frame.
enum Msg {
    Frame {
        key: bool,
        recovery: bool,
        capture_us: u64,
        encode_us: u32,
        input_seq: u32,
        buf: Vec<u8>,
        at: usize,
    },
    Cursor {
        serial: u32,
        size: (u16, u16),
        hot: (u16, u16),
        rgba: Vec<u8>,
    },
    CursorVisible(bool, bool),
    Notice(u8),
    Stream(StreamInfo),
    Report(String),
    ScreenUp,
    ScreenGone,
}

static POOL: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());

/// A writer to a helper; `None` while there's none.
type Out = Mutex<Option<(File, Vec<u8>)>>;

fn send(out: &Out, m: &ToHelper) {
    let mut g = lock(out);
    if let Some((f, buf)) = g.as_mut() {
        m.encode(buf);
        if write_message(f, buf).is_err() {
            *g = None;
        }
    }
}

/// What the broker knows about the screen helper between sessions.
#[derive(Default)]
struct Screen {
    /// Its screen: width, height, refresh (0 = not known yet).
    display: Mutex<(u16, u16, u16)>,
    /// Its latest clipboard results line (from the clipboard helper).
    clip_line: Mutex<String>,
    /// The viewer's connection, for the clipboard helper's messages while a
    /// session is on: written from the clipboard pipe's thread, so file
    /// data never queues with the video.
    clip_to_viewer: Mutex<Option<glass_core::clipboard::FrameWriter>>,
    /// The viewer's sound, for the clipboard helper's frames while a
    /// session is on (M4b step 4).
    sound_to_viewer: Mutex<Option<glass_core::net::AudioOut>>,
    /// The clipboard helper's last sound results line.
    sound_line: Mutex<String>,
}

/// Tells the clipboard helper to start or stop the sound.
fn sound_switch(out: &Out, on: bool) {
    let mut g = lock(out);
    if let Some((f, buf)) = g.as_mut() {
        glass_core::media_link::encode_sound_switch(on, buf);
        if write_message(f, buf).is_err() {
            *g = None;
        }
    }
}

/// Tells the clipboard helper where the viewer wants the sound (v21).
fn sound_mode(out: &Out, mode: u8) {
    let mut g = lock(out);
    if let Some((f, buf)) = g.as_mut() {
        glass_core::media_link::encode_sound_mode(mode, buf);
        if write_message(f, buf).is_err() {
            *g = None;
        }
    }
}

fn read_screen(mut rx: File, tx: mpsc::Sender<Msg>, screen: Arc<Screen>) {
    let _ = tx.send(Msg::ScreenUp);
    loop {
        let mut buf = lock(&POOL).pop().unwrap_or_default();
        let Ok(kind) = read_message(&mut rx, &mut buf) else {
            break;
        };
        let msg = match ToBroker::decode(kind, &buf) {
            Some(ToBroker::Frame {
                key,
                recovery,
                capture_us,
                encode_us,
                input_seq,
                data,
            }) => {
                let at = buf.len() - data.len();
                Msg::Frame {
                    key,
                    recovery,
                    capture_us,
                    encode_us,
                    input_seq,
                    at,
                    buf,
                }
            }
            Some(ToBroker::Display { width, height, fps }) => {
                *lock(&screen.display) = (width, height, fps);
                continue;
            }
            Some(ToBroker::Cursor(c)) => Msg::Cursor {
                serial: c.serial,
                size: (c.width, c.height),
                hot: (c.hot_x, c.hot_y),
                rgba: c.rgba.to_vec(),
            },
            Some(ToBroker::CursorVisible(v, c)) => Msg::CursorVisible(v, c),
            Some(ToBroker::Notice(n)) => Msg::Notice(n),
            Some(ToBroker::StreamChange(i)) => Msg::Stream(i),
            Some(ToBroker::Report(r)) => Msg::Report(r.to_string()),
            _ => continue,
        };
        if tx.send(msg).is_err() {
            return;
        }
    }
    let _ = tx.send(Msg::ScreenGone);
}

fn read_clip(mut rx: File, screen: Arc<Screen>, out: &Out) {
    // A helper that starts mid-session (the user signed in through Glass
    // after connecting) missed the session's start: sound on now.
    if lock(&screen.sound_to_viewer).is_some() {
        sound_switch(out, true);
    }
    let mut buf = Vec::new();
    let mut pcm: Vec<f32> = Vec::with_capacity(glass_core::audio::FRAME_LEN);
    while let Ok(kind) = read_message(&mut rx, &mut buf) {
        match ToBroker::decode(kind, &buf) {
            Some(ToBroker::Sound { capture_us, pcm: b }) => {
                pcm.clear();
                pcm.extend(b.as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c)));
                if pcm.len() == glass_core::audio::FRAME_LEN {
                    if let Some(o) = lock(&screen.sound_to_viewer).as_ref() {
                        o.send(&pcm, capture_us);
                    }
                }
            }
            Some(ToBroker::SoundSummary(s)) => *lock(&screen.sound_line) = s.to_string(),
            Some(ToBroker::ClipFrame(f)) => {
                if let Some(to) = lock(&screen.clip_to_viewer).as_ref() {
                    to(f);
                }
            }
            Some(ToBroker::ClipSummary(s)) => *lock(&screen.clip_line) = s.to_string(),
            _ => {}
        }
    }
}

/// Who may be the clipboard helper: a check on the connecting process.
pub type ClipCheck = Box<dyn Fn(u32) -> bool + Send>;

/// Accepts helpers on `name` for ever, keeping `out` pointing at the newest.
fn serve(
    name: String,
    allow: Vec<String>,
    check: ClipCheck,
    out: Arc<Out>,
    reader: impl Fn(File) + Send + 'static,
) {
    std::thread::spawn(move || {
        let mut server = pipe::Server::new(&name, &allow);
        loop {
            match server.accept(&*check) {
                Ok(link) => {
                    *lock(&out) = Some((link.tx, Vec::with_capacity(4096)));
                    reader(link.rx);
                }
                Err(e) => {
                    println!("Helper pipe {name}: {e}");
                    std::thread::sleep(Duration::from_secs(2));
                }
            }
        }
    });
}

/// `glass-cli broker` (local tests) and the service: keeps viewers'
/// sessions; helpers connect on the `--pipes` name. `*_allow`: SIDs (or
/// SDDL aliases) besides SYSTEM allowed on each pipe; `clip_ok`: who may be
/// the clipboard helper.
pub fn run(
    args: &[String],
    ui: HostUi,
    screen_allow: Vec<String>,
    clip_allow: Vec<String>,
    clip_ok: ClipCheck,
) -> Res<()> {
    let HostUi {
        event,
        line,
        report: mut on_report,
        stop,
        end,
    } = ui;
    let line = Mutex::new(line);
    let say = |s: &str| (lock(&line))(s);
    let a = parse(args)?;
    let device = crate::device()?;
    let opts = HostOptions {
        fixed_pin: a.pin.clone(),
        ask: None,
        events: event,
        host_os: glass_core::protocol::HOST_OS_WINDOWS,
        // View modes mid-session: the virtual display resized in place.
        host_caps: glass_core::protocol::HOST_CAP_444
            | glass_core::protocol::HOST_CAP_SCORECARD
            | glass_core::protocol::HOST_CAP_RFI
            | if super::vdisplay::installed() {
                glass_core::protocol::HOST_CAP_VIEW_MODES
            } else {
                0
            },
        anywhere: a.anywhere,
        // In the service: started in the signed-in user's session.
        tests: Some(Box::new(|plan, _from| super::service::start_test(plan))),
    };
    let mut listener = if a.local {
        HostListener::bind_on(std::net::Ipv4Addr::LOCALHOST, a.port, device.clone(), opts)?
    } else {
        HostListener::bind(a.port, device.clone(), opts)?
    };
    let port = listener.port();
    let head = format!(
        "{} | host: the Glass service (connection kept across session switches) | HEVC {} Mbps | port {port}\n",
        crate::banner(),
        a.mbps
    );
    say(head.trim_end());
    if !a.local {
        let id = fingerprint_short(&device.fingerprint());
        let v4 = match lan_ip() {
            Some(std::net::IpAddr::V4(v4)) => Some(v4),
            _ => None,
        };
        let _ = v4; // the record's address comes from `netif`, kept up to date
        if let Err(e) = mdns::advertise_kept(&device.name, port, &id) {
            say(&format!("(Not listed on the network: {e}.)"));
        }
    }

    let (tx, rx) = mpsc::channel::<Msg>();
    let screen = Arc::new(Screen::default());
    let screen_out: Arc<Out> = Arc::new(Mutex::new(None));
    let clip_out: Arc<Out> = Arc::new(Mutex::new(None));
    {
        let (tx1, sc) = (tx.clone(), screen.clone());
        serve(
            format!("{}-screen", a.pipes),
            screen_allow,
            Box::new(|_| true), // the DACL: SYSTEM (and the test user) only
            screen_out.clone(),
            move |r| read_screen(r, tx1.clone(), sc.clone()),
        );
        let (sc, co) = (screen.clone(), clip_out.clone());
        serve(
            format!("{}-clip", a.pipes),
            clip_allow,
            clip_ok,
            clip_out.clone(),
            move |r| read_clip(r, sc.clone(), &co),
        );
    }
    drop(tx);

    while !stop.load(Ordering::Relaxed) {
        // Let a starting screen helper say what's on screen first, so the
        // viewer's first picture is the right size (m5c-test9 showed a
        // placeholder 1280x720 for a moment).
        let until = clock::now_us() + 5_000_000;
        while lock(&screen.display).0 == 0
            && clock::now_us() < until
            && !stop.load(Ordering::Relaxed)
        {
            std::thread::sleep(Duration::from_millis(50));
        }
        let (w, h, fps) = *lock(&screen.display);
        let info = StreamInfo {
            codec: CODEC_HEVC,
            chroma: CHROMA_420,
            // Not known yet: the helper's first StreamChange says.
            width: if w == 0 { 1280 } else { w },
            height: if h == 0 { 720 } else { h },
            fps: if fps == 0 { 60 } else { fps },
            mode: glass_core::protocol::MODE_HOST_SCREEN,
        };
        say(&format!("\nWaiting for a viewer on port {port} ..."));
        let so = screen_out.clone();
        let mut sas = super::sas::SasWatch::default();
        let sink: glass_core::net::InputSink = Box::new(move |action| {
            if let glass_core::input::InputAction::Key { hid, down } = action {
                if sas.key(hid, down) {
                    super::sas::send();
                }
            }
            send(&so, &ToHelper::Input(action))
        });
        let accepted = listener.accept(info, sink);
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let mut session = match accepted {
            Ok(Some(s)) => s,
            Ok(None) => continue,
            Err(e) => {
                say(&format!("A connection attempt failed: {e}"));
                continue;
            }
        };
        say(&format!(
            "Viewer connected: \"{}\" from {} (encrypted)",
            session.peer_name,
            session.peer_tcp.ip()
        ));
        // Stale messages from before (a helper's last frames) go.
        while let Ok(m) = rx.try_recv() {
            if let Msg::Frame { buf, .. } = m {
                lock(&POOL).push(buf);
            }
        }
        // The viewer's clipboard messages go to the clipboard helper.
        let co = clip_out.clone();
        session.relay_clipboard(Some(Box::new(move |f: &[u8]| {
            let mut g = lock(&co);
            if let Some((file, buf)) = g.as_mut() {
                encode_clip_to_helper(f, buf);
                if write_message(file, buf).is_err() {
                    *g = None;
                }
            }
            true
        })));
        *lock(&screen.clip_to_viewer) = Some(session.clip_sender());
        // The sound, captured by the clipboard helper as the user.
        lock(&screen.sound_line).clear();
        *lock(&screen.sound_to_viewer) = Some(session.audio_out());
        sound_switch(&clip_out, true);
        let start = ToHelper::Start {
            hello: session.viewer,
            // Address, then the viewer's name (the helper's notice).
            peer: format!("{}\t{}", session.peer_tcp, session.peer_name),
        };
        send(&screen_out, &start);
        let t0 = clock::now_us();
        let (mut frame_id, mut idrs, mut not_sent, mut switches) = (0u32, 0u32, 0u32, 0u32);
        let mut send_ring = StatRing::new();
        // This PC's Wi-Fi link during the session (M4 step 5).
        let wifi = wlan::WifiWatch::start();
        // Encoded in the helper -> handed to the network here (the pipe hop).
        let mut hop = StatRing::new();
        let mut seq = 0u32;
        let mut tuned_sent = [None; glass_core::protocol::TUNE_KEYS as usize];
        let mut cap_sent: Option<u32> = None;
        let mut period_sent: Option<u32> = None;
        let mut helper_report = String::new();
        let mut gap_since: Option<u64> = None;
        let mut gaps = StatRing::new();
        let mut error = None;
        // The viewer's sound on/off (v21), passed on to the helper: on each
        // change, and every second while off (a helper that joins late).
        let sound_out = session.audio_out();
        let (mut mode_sent, mut mode_again) = (glass_core::protocol::SOUND_MODE_VIEWER, 0u64);
        // The helper's latest notice, and until when the Ctrl+Alt+Del one
        // is shown over it.
        let mut notice = glass_core::protocol::NOTICE_NONE;
        let mut sas_shown_until: Option<u64> = None;
        while session.connected() && !stop.load(Ordering::Relaxed) && !end.load(Ordering::Relaxed) {
            // Bit 7: the capture thread's "Pro Audio" class (`TUNE_SOUND_PRIO`,
            // on unless a trial says 0), which the helper applies.
            let prio = session.tuned(glass_core::protocol::TUNE_SOUND_PRIO) != Some(0);
            let tone = session.tuned(glass_core::protocol::TUNE_TEST_SOUND) == Some(1);
            let m = sound_out.mode()
                | if prio { super::sound::PRIO_BIT } else { 0 }
                | if tone { super::sound::TONE_BIT } else { 0 };
            let now = clock::now_us();
            // Again every second while it isn't plain "to the viewer" (with
            // the priority bit, always): a helper that joins late, or starts
            // its capture again, gets it.
            if m != mode_sent || (m != glass_core::protocol::SOUND_MODE_VIEWER && now >= mode_again)
            {
                sound_mode(&clip_out, m);
                mode_sent = m;
                mode_again = now + 1_000_000;
            }
            if let Some(n) = super::sas::take_note() {
                // Not allowed here: the viewer is told, for a few seconds.
                if n == super::sas::NEEDS_POLICY {
                    let _ = session.send_notice(glass_core::protocol::NOTICE_SAS_NEEDS_POLICY);
                    sas_shown_until = Some(now + 8_000_000);
                }
                say(&n);
            }
            if sas_shown_until.is_some_and(|t| now >= t) {
                sas_shown_until = None;
                let _ = session.send_notice(notice);
            }
            match rx.recv_timeout(Duration::from_millis(2)) {
                Ok(Msg::Frame {
                    key,
                    recovery,
                    capture_us,
                    encode_us,
                    input_seq,
                    buf,
                    at,
                }) => {
                    if let Some(since) = gap_since.take() {
                        gaps.push((clock::now_us() - since) as u32);
                    }
                    let f = OutFrame {
                        frame_id,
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
                    frame_id = frame_id.wrapping_add(1);
                    let out = clock::now_us();
                    hop.push(out.saturating_sub(capture_us + encode_us as u64) as u32);
                    match session.send_frame(&f, &buf[at..]) {
                        Ok(true) => {
                            send_ring.push((clock::now_us() - out) as u32);
                            idrs += key as u32;
                        }
                        Ok(false) => not_sent += 1,
                        Err(e) => error = Some(format!("send failed: {e}")),
                    }
                    lock(&POOL).push(buf);
                }
                Ok(Msg::Cursor {
                    serial,
                    size,
                    hot,
                    rgba,
                }) => {
                    let _ = session.send_cursor(&CursorShape {
                        serial,
                        width: size.0,
                        height: size.1,
                        hot_x: hot.0,
                        hot_y: hot.1,
                        rgba: &rgba,
                    });
                }
                Ok(Msg::CursorVisible(v, c)) => {
                    let _ = session.send_cursor_visible(v, c);
                }
                Ok(Msg::Notice(n)) => {
                    notice = n;
                    if sas_shown_until.is_none() {
                        let _ = session.send_notice(n);
                    }
                }
                Ok(Msg::Stream(i)) => {
                    let _ = session.send_stream_change(i);
                }
                Ok(Msg::Report(r)) => helper_report = r,
                Ok(Msg::ScreenUp) => {
                    // A new screen helper mid-session: carry on with it.
                    switches += 1;
                    send(&screen_out, &start);
                    send(&screen_out, &ToHelper::InputSeq(seq));
                    say("The screen helper changed (a Windows session switch); the viewer stays connected.");
                }
                Ok(Msg::ScreenGone) => gap_since = Some(clock::now_us()),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            if error.is_some() {
                break;
            }
            if session.take_keyframe_request() {
                send(&screen_out, &ToHelper::Keyframe);
            }
            if let Some((mode, allow_444)) = session.take_mode_request() {
                send(&screen_out, &ToHelper::SetMode { mode, allow_444 });
            }
            if let Some(b) = session.take_video_rate() {
                send(&screen_out, &ToHelper::Bitrate(b));
            }
            // The viewer's frame-rate cap, as it changes.
            let cap = session.frame_cap();
            if cap != cap_sent {
                cap_sent = cap;
                send(&screen_out, &ToHelper::FrameCap(cap.unwrap_or(0) as u16));
            }
            // A loss the viewer wants recovered without a keyframe (v20).
            if let Some(good) = session.take_lost_frames() {
                send(&screen_out, &ToHelper::LostFrames(good));
            }
            // The viewer's refresh and send shifts (v20).
            let shift = session.take_pace_shift();
            let period = session.pace_period_ns();
            if shift != 0 || period != period_sent {
                period_sent = period;
                send(
                    &screen_out,
                    &ToHelper::Pace {
                        period_ns: period.unwrap_or(0),
                        shift_us: shift,
                    },
                );
            }
            // A scorecard session's trial values, as they come.
            for key in 1..glass_core::protocol::TUNE_KEYS {
                let v = session.tuned(key);
                if v.is_some() && v != tuned_sent[key as usize] {
                    tuned_sent[key as usize] = v;
                    send(
                        &screen_out,
                        &ToHelper::Tune {
                            key,
                            value: v.unwrap_or(0),
                        },
                    );
                }
            }
            let now = session.input_seq();
            if now != seq {
                seq = now;
                send(&screen_out, &ToHelper::InputSeq(seq));
            }
        }
        end.store(false, Ordering::Relaxed);
        // The helper puts the screen back and sends its part of the results;
        // the clipboard helper stops the sound and sends its line.
        send(&screen_out, &ToHelper::Stop);
        sound_switch(&clip_out, false);
        let until = clock::now_us() + 3_000_000;
        while helper_report.is_empty() && clock::now_us() < until {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(Msg::Report(r)) => helper_report = r,
                Ok(Msg::Frame { buf, .. }) => lock(&POOL).push(buf),
                _ => {}
            }
        }
        session.relay_clipboard(None);
        *lock(&screen.clip_to_viewer) = None;
        *lock(&screen.sound_to_viewer) = None;
        let secs = (clock::now_us() - t0) as f64 / 1e6;
        let c = session.counters();
        let ic = c.input;
        let mut r = String::new();
        let _ = writeln!(
            r,
            "Session with \"{}\" ({}) ended after {:.1} s ({})",
            session.peer_name,
            session.peer_tcp,
            secs,
            error
                .clone()
                .or_else(|| session.end_reason())
                .unwrap_or_else(|| "viewer left".into())
        );
        let _ = writeln!(
            r,
            "  frames sent {} ({:.1} fps), IDRs {idrs}, viewer keyframe requests {}, not sent (viewer not ready) {not_sent}",
            c.frames_sent,
            c.frames_sent as f64 / secs,
            c.keyframe_requests
        );
        let _ = writeln!(
            r,
            "  bitrate {:.1} Mbps avg | {} packets",
            c.bytes_sent as f64 * 8.0 / secs / 1e6,
            c.packets_sent
        );
        let _ = writeln!(r, "{}", fmt_line("send (packetise)", &send_ring.summary()));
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
        let _ = writeln!(r, "  {}", wifi.line());
        let _ = writeln!(r, "{}", fmt_line("helper -> service", &hop.summary()));
        let _ = writeln!(
            r,
            "  session switches with the viewer kept connected: {switches}{}",
            if gaps.summary().count > 0 {
                format!(
                    " (picture paused for {})",
                    fmt_line("", &gaps.summary()).trim()
                )
            } else {
                String::new()
            }
        );
        // The screen helper's lines, without its own first line.
        for l in helper_report.lines().skip(1) {
            let _ = writeln!(r, "{l}");
        }
        let _ = writeln!(
            r,
            "  input: {} packets | {} keys, {} clicks, {} scrolls, {} moves | repaired {}",
            ic.packets, ic.keys, ic.clicks, ic.scrolls, ic.moves, ic.repaired
        );
        let _ = writeln!(
            r,
            "  rejected UDP datagrams (failed decryption or replays): {}",
            c.rejected_datagrams
        );
        let _ = writeln!(r, "  network listing (m5-test174): {}", mdns::summary());
        let clip_line = lock(&screen.clip_line).clone();
        let _ = writeln!(
            r,
            "  clipboard: {}",
            if !a.clipboard {
                "off".to_string()
            } else if clip_line.is_empty() {
                "no clipboard helper (nobody signed in on this PC's screen)".to_string()
            } else {
                clip_line
            }
        );
        // The clipboard helper's sound line comes after it stops.
        let until = clock::now_us() + 1_000_000;
        while lock(&screen.sound_line).is_empty()
            && lock(&clip_out).is_some()
            && clock::now_us() < until
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        let sound_line = lock(&screen.sound_line).clone();
        let _ = writeln!(
            r,
            "  {}",
            if sound_line.is_empty() {
                "sound (M4b): none (nobody signed in on this PC's screen)".to_string()
            } else {
                sound_line
            }
        );
        drop(session);
        let report = format!("{head}{r}");
        say(&report);
        on_report(&report);
    }
    mdns::unadvertise();
    Ok(())
}

/// Wakes a broker blocked waiting for a viewer (after setting its stop flag).
pub fn wake(port: u16) {
    let _ = std::net::TcpStream::connect_timeout(
        &std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port)),
        Duration::from_millis(500),
    );
}
