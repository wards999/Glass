//! Live-stream sessions over the LAN, paired devices only (M6).
//!
//! - Control: one TCP connection inside mutual TLS 1.3 (`tls.rs`). Each side
//!   checks the other's certificate fingerprint against its paired devices
//!   (`identity.rs`) before acting on anything. An unknown viewer may only
//!   pair (PIN, `pairing.rs`); it can't get a session.
//!   Messages: Hello/Welcome, ping/pong clock sync, keyframe requests,
//!   pointer shape/visibility, notices, Bye.
//! - Video: UDP host -> viewer. The viewer first sends a "punch" datagram to
//!   the host's UDP port so the host learns where to send (and stateful
//!   firewalls on the viewer side let the replies in).
//! - Input: UDP viewer -> host on the same sockets (`input.rs`).
//! - Every UDP datagram is AES-128-GCM sealed (`seal.rs`) with per-session,
//!   per-direction keys from the TLS exporter, so only the paired peer in
//!   this session can produce or read them.
//!
//! The host side is driven by the app's capture/encode loop
//! ([`HostSession::send_frame`]) and injects input from a callback on its UDP
//! thread; the client side runs its own receive and control threads and hands
//! complete frames to one consumer thread through a fixed-size queue
//! ([`Client::wait_frame`]).
//! LATER(M3b): IPv6. LATER(M7): more than one viewer at a time.

use crate::clock::{self, ClockSync};
use crate::identity::{
    clean_name, fingerprint_short, seen_id, Device, Fingerprint, Peer, SeenId, ROLE_HOST,
    ROLE_VIEWER,
};
use crate::input::{
    InputAction, InputApplier, InputCounters, InputPacket, InputSender, MAX_INPUT_DATAGRAM,
};
use crate::packet::{OutFrame, Packetiser, Reassembler, ReassemblyStats};
use crate::pairing::{self, PinState};
use crate::protocol::{
    decode_punch, encode_pair, encode_punch, Control, ControlError, CursorShape, Message,
    StreamInfo, CONTROL_MAX, FRAME_MAX, MAX_SEEN_BY, PAIR_CONFIRM, PAIR_PAKE, PAIR_READY,
    PAIR_START, PROTOCOL_VERSION, PUNCH_SIZE, REJECT_BUSY, REJECT_DENIED, REJECT_LOOP,
    REJECT_NOT_PAIRED, REJECT_PAIRING_LOCKED, REJECT_VERSION, REJECT_WRONG_PIN,
};
use crate::seal::{Opener, Sealer, Secret, WIRE_MAX};
use crate::tls::{self, Channel, TlsReader, TlsWriter};
use std::cell::UnsafeCell;
use std::io::{self, Read};
use std::net::{
    IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream, ToSocketAddrs, UdpSocket,
};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// UDP socket buffers. A 1440p IDR is a burst of ~150 datagrams; 4 MB also
/// rides out short scheduling hiccups at 80-150 Mbps.
const SOCKET_BUFFER: usize = 4 << 20;
const PING_INTERVAL_US: u64 = 500_000;
/// What a control connection's last read says about why it ended.
const GOODBYE: &str = "it said goodbye";
fn end_why(r: &io::Result<bool>) -> String {
    match r {
        Ok(false) => "the other side closed the connection".into(),
        Err(e) if e.kind() == io::ErrorKind::ConnectionAborted => GOODBYE.into(),
        Err(e) => format!("connection error: {e}"),
        Ok(true) => String::new(),
    }
}

/// A viewer silent this long (no pings, 10 missed) has gone.
const VIEWER_SILENCE_US: u64 = 5_000_000;
/// Faster pings right after connecting so the clock offset settles quickly.
const FAST_PINGS: u32 = 8;
const KEYFRAME_RETRY_US: u64 = 250_000;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a viewer waits for Welcome (the host may be asking its user).
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(60);
/// TLS exporter label for the media keys (context = session id).
const MEDIA_LABEL: &[u8] = b"EXPORTER-glass-media";

fn udp_socket(bind: SocketAddrV4) -> io::Result<UdpSocket> {
    let s = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None)?;
    // Best effort: the OS may cap these.
    let _ = s.set_recv_buffer_size(SOCKET_BUFFER);
    let _ = s.set_send_buffer_size(SOCKET_BUFFER);
    s.bind(&SocketAddr::V4(bind).into())?;
    Ok(s.into())
}

fn send_control(w: &TlsWriter, msg: Control) -> io::Result<()> {
    let mut buf = [0u8; CONTROL_MAX];
    let n = msg.encode(&mut buf);
    w.write_all(&buf[..n])
}

/// Exactly one clipboard message (17-21)?
fn is_clip_frame(frame: &[u8]) -> bool {
    matches!(
        Message::decode(frame),
        Ok((
            Message::Clip(_)
                | Message::FileData(_)
                | Message::FileCancel(_)
                | Message::FileRequest(_)
                | Message::FileRate(_),
            n
        )) if n == frame.len()
    )
}

/// A clipboard link's writer onto a session's connection.
fn frame_writer(w: TlsWriter) -> crate::clipboard::FrameWriter {
    Box::new(move |f: &[u8]| w.write_all(f).is_ok())
}

fn send_pair(w: &TlsWriter, kind: u8, body: &[u8]) -> io::Result<()> {
    let mut b = Vec::with_capacity(body.len() + 3);
    if !encode_pair(kind, body, &mut b) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "bad pairing message",
        ));
    }
    w.write_all(&b)
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_string())
}

/// (host -> viewer, viewer -> host) media secrets for this session.
fn media_secrets(w: &TlsWriter, session_id: u32) -> io::Result<(Secret, Secret)> {
    let mut out = [0u8; 64];
    w.export(MEDIA_LABEL, &session_id.to_be_bytes(), &mut out)?;
    let mut a = [0u8; 32];
    let mut b = [0u8; 32];
    a.copy_from_slice(&out[..32]);
    b.copy_from_slice(&out[32..]);
    Ok((a, b))
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn is_timeout(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

/// A handshake-time message, owned.
enum Incoming {
    Control(Control),
    Pair(u8, Vec<u8>),
    Results(Vec<u8>),
}

/// Accumulates control bytes and yields whole messages. The buffer holds
/// the largest frame (a pointer image); it's allocated once per connection.
struct ControlReader {
    buf: Vec<u8>,
    len: usize,
    /// Give up reading after this (the handshake budget, M6b).
    until: Option<std::time::Instant>,
}

impl ControlReader {
    fn new() -> Self {
        Self {
            buf: vec![0; FRAME_MAX + 1024],
            len: 0,
            until: None,
        }
    }

    /// `Ok(false)` = peer closed. Timeouts come back as errors.
    fn read_more(&mut self, s: &mut impl Read) -> io::Result<bool> {
        if self.until.is_some_and(|u| std::time::Instant::now() >= u) {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let n = s.read(&mut self.buf[self.len..])?;
        self.len += n;
        Ok(n > 0)
    }

    fn drain(&mut self, on_msg: &mut impl FnMut(Message<'_>) -> io::Result<()>) -> io::Result<()> {
        let mut used = 0;
        loop {
            match Message::decode(&self.buf[used..self.len]) {
                Ok((m, n)) => {
                    used += n;
                    on_msg(m)?;
                }
                Err(ControlError::Incomplete) => break,
                Err(ControlError::Malformed) => return Err(invalid("bad control message")),
            }
        }
        self.buf.copy_within(used..self.len, 0);
        self.len -= used;
        Ok(())
    }

    /// Reads once (honouring the stream's read timeout) and calls `on_msg` for
    /// each complete message. `Ok(false)` = peer closed.
    fn read(
        &mut self,
        s: &mut impl Read,
        mut on_msg: impl FnMut(Message<'_>) -> io::Result<()>,
    ) -> io::Result<bool> {
        // Anything left over from the handshake first.
        self.drain(&mut on_msg)?;
        match self.read_more(s) {
            Ok(false) => return Ok(false),
            Ok(true) => {}
            Err(e) if is_timeout(&e) => return Ok(true),
            Err(e) => return Err(e),
        }
        self.drain(&mut on_msg)?;
        Ok(true)
    }

    /// Blocks (up to the stream's read timeout per read) for exactly one
    /// message, leaving anything after it buffered. Pointer shapes are skipped.
    fn read_one(&mut self, s: &mut impl Read) -> io::Result<Incoming> {
        loop {
            let got = match Message::decode(&self.buf[..self.len]) {
                Ok((m, n)) => {
                    let got = match m {
                        Message::Control(c) => Some(Incoming::Control(c)),
                        Message::Pair { kind, body } => Some(Incoming::Pair(kind, body.to_vec())),
                        Message::Results(b) => Some(Incoming::Results(b.to_vec())),
                        Message::Cursor(_)
                        | Message::Clip(_)
                        | Message::FileData(_)
                        | Message::FileCancel(_)
                        | Message::FileRequest(_)
                        | Message::FileRate(_) => None,
                    };
                    self.buf.copy_within(n..self.len, 0);
                    self.len -= n;
                    got
                }
                Err(ControlError::Incomplete) => {
                    if !self.read_more(s)? {
                        return Err(io::ErrorKind::UnexpectedEof.into());
                    }
                    None
                }
                Err(ControlError::Malformed) => return Err(invalid("bad control message")),
            };
            if let Some(g) = got {
                return Ok(g);
            }
        }
    }
}

fn pack_v4(a: SocketAddrV4) -> u64 {
    ((u32::from(*a.ip()) as u64) << 16) | a.port() as u64
}

fn unpack_v4(v: u64) -> Option<SocketAddrV4> {
    (v != 0).then(|| SocketAddrV4::new(Ipv4Addr::from((v >> 16) as u32), v as u16))
}

fn new_session_id() -> u32 {
    use ring::rand::SecureRandom;
    let mut b = [0u8; 4];
    if ring::rand::SystemRandom::new().fill(&mut b).is_err() {
        b = (clock::now_us() as u32).to_be_bytes();
    }
    u32::from_be_bytes(b).max(1)
}

// ---------------------------------------------------------------------------
// Host

/// What happened on the host that its user should see.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostEvent {
    /// A device asked to pair: show this PIN. `new` = not shown before.
    PairingPin {
        device: String,
        pin: String,
        new: bool,
        addr: SocketAddr,
    },
    /// Pairing succeeded: `device` may now view and control this machine.
    Paired { device: String },
    /// A wrong (or expired) PIN; `left` more tries for the current PIN.
    WrongPin { device: String, left: u32 },
    /// Too many wrong PINs: pairing is off until the host restarts.
    PairingLocked,
    /// A device that isn't paired (or was forgotten) tried to connect.
    Refused {
        fingerprint: String,
        addr: SocketAddr,
    },
    /// The user said no to a paired device ("ask before each connection").
    Denied { device: String },
    /// Refused: the connection would loop (`device` is this machine, or
    /// already sees it).
    Loop { device: String },
}

/// "Ask before each connection": true = allow this paired viewer.
pub type AskFn = Box<dyn FnMut(&Peer) -> bool + Send>;

/// Host behaviour.
pub struct HostOptions {
    /// Fixed pairing PIN (test tools only). `None`: a random PIN per request.
    pub fixed_pin: Option<String>,
    /// Asked before each connection of a paired viewer; `None` = always allow.
    pub ask: Option<AskFn>,
    pub events: Box<dyn FnMut(HostEvent) + Send>,
    /// What this host is (`protocol::HOST_OS_*`), told to viewers.
    pub host_os: u8,
    /// What it can do (`protocol::HOST_CAP_*`), told to viewers.
    pub host_caps: u8,
    /// Accept connections from any address. Off (the default, M6b): only
    /// from the local network and VPNs (`is_local`).
    pub anywhere: bool,
    /// Test sessions started from a paired device (v23, ADR 0038): starts
    /// one, giving a `TEST_*` code. `None`: refused as not allowed.
    pub tests: Option<crate::testreq::TestFn>,
}

impl Default for HostOptions {
    fn default() -> Self {
        Self {
            fixed_pin: None,
            ask: None,
            host_os: crate::protocol::HOST_OS_UNKNOWN,
            host_caps: 0,
            anywhere: false,
            tests: None,
            events: Box::new(|_| {}),
        }
    }
}

/// Listens for viewers: TCP control and UDP media on the same port number.
pub struct HostListener {
    tcp: TcpListener,
    udp: UdpSocket,
    device: Arc<Device>,
    tls: Arc<rustls::ServerConfig>,
    opts: HostOptions,
    pins: PinState,
    gate: Gate,
    /// Connections turned away before TLS (outside the local network, or
    /// over the limits).
    turned_away: u64,
    /// While a session runs: answers other viewers "busy" (see [`BusyDoor`]).
    busy: Option<BusyDoor>,
    /// A viewer the busy door held while the session ended: `accept` goes on
    /// with it.
    handover: Option<Handover>,
}

/// A connection past its handshake and first message.
struct Handover {
    ch: Channel,
    reader: ControlReader,
    peer: SocketAddr,
    first: Incoming,
}

/// A paired viewer arriving just as a session ends (a reconnect right after
/// a disconnect) waits this long for it to end before hearing "busy".
const BUSY_GRACE: Duration = Duration::from_secs(3);

/// While a session runs nobody calls `accept`, so a second viewer's
/// connection sat unanswered until its handshake timed out ("handshake
/// failed"). This thread answers it instead: paired viewers hear
/// `REJECT_BUSY` (after [`BUSY_GRACE`]), and stops when `accept` is next
/// called, handing over a viewer still waiting.
struct BusyDoor {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<Option<Handover>>,
}

impl BusyDoor {
    fn open(
        tcp: &TcpListener,
        tls: &Arc<rustls::ServerConfig>,
        device: &Arc<Device>,
        anywhere: bool,
    ) -> Option<Self> {
        let l = tcp.try_clone().ok()?;
        l.set_nonblocking(true).ok()?;
        let stop = Arc::new(AtomicBool::new(false));
        let (s, tls, device) = (stop.clone(), tls.clone(), device.clone());
        let thread = std::thread::spawn(move || {
            while !s.load(Ordering::Relaxed) {
                match l.accept() {
                    Ok((tcp, peer)) if anywhere || is_local(peer.ip()) => {
                        if let Ok(Some(h)) = Self::answer(tcp, peer, &tls, &device, &s) {
                            return Some(h);
                        }
                    }
                    Ok(_) => {}
                    Err(_) => std::thread::sleep(Duration::from_millis(50)),
                }
            }
            None
        });
        Some(Self { stop, thread })
    }

    /// One connection during a session: the handshake (bounded), then busy.
    fn answer(
        tcp: TcpStream,
        peer: SocketAddr,
        tls: &Arc<rustls::ServerConfig>,
        device: &Device,
        stop: &AtomicBool,
    ) -> io::Result<Option<Handover>> {
        tcp.set_nonblocking(false)?;
        tcp.set_nodelay(true)?;
        tcp.set_read_timeout(Some(HANDSHAKE_READ))?;
        let until = std::time::Instant::now() + HANDSHAKE_BUDGET;
        let mut ch = tls::handshake_by(tcp, tls::server_conn(tls)?, Some(until))?;
        let mut reader = ControlReader::new();
        reader.until = Some(until);
        let first = reader.read_one(&mut ch.reader)?;
        let Incoming::Control(Control::Hello { version, .. }) = first else {
            return Ok(None);
        };
        let reason = if version != PROTOCOL_VERSION {
            REJECT_VERSION
        } else if device.peer_with(&ch.peer, ROLE_VIEWER).is_none() {
            REJECT_NOT_PAIRED
        } else {
            let since = std::time::Instant::now();
            while since.elapsed() < BUSY_GRACE {
                if stop.load(Ordering::Relaxed) {
                    return Ok(Some(Handover {
                        ch,
                        reader,
                        peer,
                        first,
                    }));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            REJECT_BUSY
        };
        send_control(&ch.writer, Control::Reject { reason })?;
        Ok(None)
    }

    fn close(self, tcp: &TcpListener) -> Option<Handover> {
        self.stop.store(true, Ordering::Relaxed);
        let h = self.thread.join().ok().flatten();
        let _ = tcp.set_nonblocking(false);
        h
    }
}

impl Drop for HostListener {
    fn drop(&mut self) {
        if let Some(b) = self.busy.take() {
            b.close(&self.tcp);
        }
    }
}

/// The longest a connection may take from accepting to its first message
/// (TLS and Hello, or a pairing request): a viewer needs milliseconds. Past
/// it the connection is closed, so a slow or stalled stranger can't hold
/// up the host (it accepts one connection at a time).
pub const HANDSHAKE_BUDGET: Duration = Duration::from_secs(4);
/// How long a viewer waits for the host's recovery frame after a loss
/// before asking for a keyframe instead (µs; at least twice the round trip).
const RFI_WAIT_US: u64 = 150_000;
/// Each read meanwhile: a viewer's are milliseconds apart.
const HANDSHAKE_READ: Duration = Duration::from_secs(2);
/// Connections from one address, and from all, in `GATE_WINDOW_US`.
pub const GATE_PER_ADDR: usize = 8;
pub const GATE_TOTAL: usize = 40;
pub const GATE_WINDOW_US: u64 = 10_000_000;

/// Connection attempts in the last `GATE_WINDOW_US` (M6b): a flood from one
/// address, or from many, is turned away before any TLS work.
struct Gate {
    recent: std::collections::VecDeque<(u64, IpAddr)>,
}

impl Gate {
    fn new() -> Self {
        Self {
            recent: std::collections::VecDeque::with_capacity(GATE_TOTAL + 1),
        }
    }

    fn allow(&mut self, ip: IpAddr, now: u64) -> bool {
        if ip.is_loopback() {
            return true; // this machine itself (and its tests)
        }
        while self
            .recent
            .front()
            .is_some_and(|&(t, _)| now.saturating_sub(t) >= GATE_WINDOW_US)
        {
            self.recent.pop_front();
        }
        let from_ip = self.recent.iter().filter(|&&(_, a)| a == ip).count();
        if self.recent.len() >= GATE_TOTAL || from_ip >= GATE_PER_ADDR {
            return false;
        }
        self.recent.push_back((now, ip));
        true
    }
}

/// Whether `ip` is on a local network (M6b's "local network only"):
/// private ranges (10/8, 172.16/12, 192.168/16), link-local, loopback, and
/// 100.64/10, the shared range Tailscale gives its devices (a VPN counts as
/// local). IPv6: loopback, unique-local and link-local.
pub fn is_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => {
            let o = v.octets();
            v.is_private()
                || v.is_loopback()
                || v.is_link_local()
                || (o[0] == 100 && (64..128).contains(&o[1]))
        }
        IpAddr::V6(v) => {
            if let Some(m) = v.to_ipv4_mapped() {
                return is_local(IpAddr::V4(m));
            }
            let s = v.segments()[0];
            v.is_loopback() || (s & 0xfe00) == 0xfc00 || (s & 0xffc0) == 0xfe80
        }
    }
}

/// Host-side counters for one session.
#[derive(Debug, Clone, Copy, Default)]
#[repr(C)]
pub struct HostCounters {
    pub frames_sent: u64,
    pub packets_sent: u64,
    pub bytes_sent: u64,
    pub keyframe_requests: u32,
    pub input: InputCounters,
    /// UDP datagrams that failed authentication or were replays.
    pub rejected_datagrams: u64,
    /// FEC parity packets among `packets_sent` (M4).
    pub parity_packets: u64,
    /// The viewer's latest reported packet loss, parts per million (the FEC
    /// follows it).
    pub loss_ppm: u32,
    /// NACKs from the viewer, and data packets resent for them (M4).
    pub nacks: u64,
    pub packets_resent: u64,
    /// Video packet marking (`qos::QOS_*`), and keep-awakes sent (M4).
    pub qos: u32,
    pub keepalives: u64,
    /// Pacing (M5): frames paced, the sum and the longest of their spreads
    /// (µs), and frames whose rest was sent at once for a newer one.
    pub paced_frames: u64,
    pub pace_us_total: u64,
    pub pace_us_max: u64,
    pub hurried_frames: u64,
    /// Sound frames sent, and resent after a NACK (M4b).
    pub audio_frames: u64,
    pub audio_resent: u64,
}

/// Called on the host's UDP thread for every input action, in order.
pub type InputSink = Box<dyn FnMut(InputAction) + Send>;

/// What a viewer said about itself in `Hello` (0 = unknown).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(C)]
pub struct ViewerHello {
    pub display_w: u16,
    pub display_h: u16,
    pub refresh_hz: u16,
    /// Display scaling, percent (200 on a Retina Mac; 0 = unknown).
    pub scale_pct: u16,
    /// `protocol::CAP_*` bits.
    pub caps: u8,
    /// `protocol::MODE_*` the viewer wants.
    pub mode: u8,
}

struct HostShared {
    stop: AtomicBool,
    connected: AtomicBool,
    /// Why the control connection ended, for the results ("" not yet).
    end_why: Mutex<String>,
    keyframe: AtomicBool,
    /// `LostFrames` (v20): the viewer's last good capture time + 1 (0 none).
    lost_good: AtomicU64,
    keyframe_requests: AtomicU32,
    /// Client UDP address (IPv4 << 16 | port), 0 until the first punch.
    peer: AtomicU64,
    /// `InputApplier::applied_seq` for `FrameInfo::input_seq`.
    input_seq: AtomicU32,
    /// When the viewer last pressed or let go of a key (µs, this clock; 0
    /// none): typing holds a still picture's quality frame back, a click or
    /// a wheel step doesn't (it asks for new content).
    last_key_us: AtomicU64,
    input: Mutex<InputCounters>,
    rejected: AtomicU64,
    /// Pending `SetMode`: `1 << 16 | allow_444 << 8 | mode`, 0 = none.
    mode_req: AtomicU32,
    /// The viewer's frame-rate cap (`FrameCap`): hz + 1, 0 = never sent.
    frame_cap: AtomicU32,
    /// Where the sound goes (`Sound`, v21; `SOUND_*`).
    sound_mode: std::sync::atomic::AtomicU8,
    /// `Pace` (v20): the viewer's refresh period (ns, 0 unknown) and the
    /// shift still to apply (µs).
    pace_period_ns: AtomicU32,
    pace_shift_us: std::sync::atomic::AtomicI32,
    /// `Tune` values (value + 1; 0 = none), by key.
    tune: [AtomicU32; crate::protocol::TUNE_KEYS as usize],
    /// A scorecard session (ADR 0033): file messages stay with this link
    /// (no app clipboard), for the file part.
    scorecard: bool,
    /// A trials session (the photo test, ADR 0042): the same, for the
    /// viewer's photos.
    trials: bool,
    /// Clipboard and files, both ways (M5c).
    clip: Arc<crate::clipboard::ClipLink>,
    /// The viewer's packet loss, parts per million (M4: sizes the FEC).
    loss_ppm: AtomicU32,
    /// Pass the viewer's clipboard messages to a helper instead (ADR 0017).
    clip_relay: Mutex<Option<crate::clipboard::FrameWriter>>,
    nacks: AtomicU64,
    resent: AtomicU64,
    qos: AtomicU32,
    keepalives: AtomicU64,
    /// Sound (M4b): the encoder (made by the first `AudioOut::send`), and
    /// frames sent and resent.
    audio: Mutex<Option<crate::audio::AudioSender>>,
    audio_frames: AtomicU64,
    audio_resent: AtomicU64,
    paced: AtomicU64,
    pace_total: AtomicU64,
    pace_max: AtomicU64,
    hurried: AtomicU64,
    /// The viewer's video limit (bits/s + 1, so 0 = nothing new; 1 = no
    /// limit), taken by the encoder (M5 rate control).
    video_rate: AtomicU64,
}

/// Sends the host's sound to the viewer, from the capture thread (M4b).
/// Encodes, then seals and sends on the video's socket (one sealer: the
/// nonce never repeats). Lock order: `audio`, then `tx`.
#[derive(Clone)]
pub struct AudioOut {
    sh: Arc<HostShared>,
    tx: Arc<Mutex<VideoTx>>,
}

impl AudioOut {
    /// One 10 ms frame (`audio::FRAME_LEN` interleaved stereo samples at
    /// 48 kHz) captured at `capture_ts_us` (this machine's clock). False if
    /// the viewer isn't reachable yet or encoding failed.
    pub fn send(&self, pcm: &[f32], capture_ts_us: u64) -> bool {
        if self.mode() != crate::protocol::SOUND_MODE_VIEWER {
            return false; // the viewer turned the sound off
        }
        let Some(peer) = unpack_v4(self.sh.peer.load(Ordering::Relaxed)) else {
            return false;
        };
        let mut a = lock(&self.sh.audio);
        if a.is_none() {
            *a = crate::audio::AudioSender::new().ok();
        }
        let Some(s) = a.as_mut() else {
            return false;
        };
        let Ok(d) = s.frame(pcm, capture_ts_us) else {
            return false;
        };
        let mut t = lock(&self.tx);
        let VideoTx {
            udp, sealer, wire, ..
        } = &mut *t;
        let len = sealer.seal(d, wire);
        let ok = udp.send_to(&wire[..len], peer).is_ok();
        t.last_send_us = clock::now_us();
        self.sh.audio_frames.fetch_add(1, Ordering::Relaxed);
        ok
    }

    pub fn connected(&self) -> bool {
        self.sh.connected.load(Ordering::Relaxed) && !self.sh.stop.load(Ordering::Relaxed)
    }

    /// Where the viewer wants the sound (`SOUND_*`, v21): the capture
    /// unmutes this machine's speakers for `SOUND_MODE_HOST`.
    pub fn mode(&self) -> u8 {
        self.sh.sound_mode.load(Ordering::Relaxed)
    }

    /// The viewer's trial value for `TUNE_*` `key`, if it sent one
    /// (`HostSession::tuned`).
    pub fn tuned(&self, key: u8) -> Option<u32> {
        match self.sh.tune.get(key as usize)?.load(Ordering::Relaxed) {
            0 => None,
            v => Some(v - 1),
        }
    }
}

/// Video out: frames from the encoder and, for NACKs, resends from the UDP
/// thread. One sealer for both: its counter (the nonce) must never repeat.
/// The lock is only ever contended while a NACK is being answered.
struct VideoTx {
    udp: UdpSocket,
    packetiser: Packetiser,
    sealer: Sealer,
    wire: [u8; WIRE_MAX],
    /// Packet marking towards the viewer (redone when its address changes).
    marking: Option<crate::qos::Marking>,
    /// When anything was last sent (µs), for the keep-awakes.
    last_send_us: u64,
    /// Video datagrams waiting for their send time (M5 pacing), the recent
    /// average video rate (bytes/µs) and when the last frame was queued.
    pace: crate::pacer::PaceQueue,
    avg_rate: f64,
    last_frame_us: u64,
    /// The viewer's refresh interval (µs), for how far to spread a frame.
    refresh_us: u64,
}

impl VideoTx {
    /// Sends every queued datagram that's due by `now`.
    fn send_due(&mut self, now: u64, peer: SocketAddrV4) -> usize {
        let mut n = 0;
        while let Some(d) = self.pace.front_due(now) {
            let _ = self.udp.send_to(d, peer);
            self.pace.pop();
            n += 1;
        }
        if n > 0 {
            self.last_send_us = now;
        }
        n
    }
}

/// One connected viewer. Dropping it ends the session (and releases any
/// keys/buttons the viewer was holding).
pub struct HostSession {
    shared: Arc<HostShared>,
    out: TlsWriter,
    tx: Arc<Mutex<VideoTx>>,
    counters: HostCounters,
    cursor_buf: Vec<u8>,
    pub peer_tcp: SocketAddr,
    /// The paired viewer's name.
    pub peer_name: String,
    /// Its screen, decode capabilities and wanted view mode.
    pub viewer: ViewerHello,
    threads: Vec<JoinHandle<()>>,
}

impl HostListener {
    /// Binds `0.0.0.0:port` for TCP and UDP. `port = 0` picks a free one.
    pub fn bind(port: u16, device: Arc<Device>, opts: HostOptions) -> io::Result<Self> {
        Self::bind_on(Ipv4Addr::UNSPECIFIED, port, device, opts)
    }

    /// Like [`Self::bind`] on one interface (e.g. loopback-only for tests).
    pub fn bind_on(
        ip: Ipv4Addr,
        port: u16,
        device: Arc<Device>,
        opts: HostOptions,
    ) -> io::Result<Self> {
        // With port 0 the OS picks a free TCP port; its number may be taken
        // for UDP, so try a few.
        let mut tries = if port == 0 { 20 } else { 1 };
        let (tcp, udp) = loop {
            let tcp = TcpListener::bind((ip, port))?;
            let p = tcp.local_addr()?.port();
            match udp_socket(SocketAddrV4::new(ip, p)) {
                Ok(udp) => break (tcp, udp),
                Err(e) if tries <= 1 => return Err(e),
                Err(_) => tries -= 1,
            }
        };
        let tls = tls::server_config(&device.identity)?;
        let pins = PinState::new(opts.fixed_pin.clone());
        Ok(Self {
            tcp,
            udp,
            device,
            tls,
            opts,
            pins,
            gate: Gate::new(),
            turned_away: 0,
            busy: None,
            handover: None,
        })
    }

    pub fn port(&self) -> u16 {
        self.tcp.local_addr().map(|a| a.port()).unwrap_or(0)
    }

    pub fn device(&self) -> &Arc<Device> {
        &self.device
    }

    /// True once too many wrong PINs have switched pairing off.
    pub fn pairing_locked(&self) -> bool {
        self.pins.locked()
    }

    fn event(&mut self, e: HostEvent) {
        (self.opts.events)(e)
    }

    /// Connections turned away before TLS (outside the local network, or
    /// over the limits; M6b).
    pub fn turned_away(&self) -> u64 {
        self.turned_away
    }

    /// Waits for one connection and handles it. A paired, allowed viewer gets
    /// a session (`Some`); a pairing request or a refused device is handled
    /// here and reported through `HostOptions::events` (`None`). An error is
    /// a failed connection attempt: call again to keep listening. Input
    /// actions go to `on_input` (on the UDP thread).
    pub fn accept(
        &mut self,
        info: StreamInfo,
        on_input: InputSink,
    ) -> io::Result<Option<HostSession>> {
        if let Some(b) = self.busy.take() {
            self.handover = b.close(&self.tcp);
        }
        let r = self.accept_one(info, on_input);
        if let Ok(Some(_)) = &r {
            self.busy = BusyDoor::open(&self.tcp, &self.tls, &self.device, self.opts.anywhere);
        }
        r
    }

    fn accept_one(
        &mut self,
        info: StreamInfo,
        on_input: InputSink,
    ) -> io::Result<Option<HostSession>> {
        let (mut ch, peer_tcp, mut reader, first) = match self.handover.take() {
            Some(h) => (h.ch, h.peer, h.reader, h.first),
            None => {
                let (tcp, peer_tcp) = self.tcp.accept()?;
                // Before any TLS work (M6b): only the local network unless
                // told otherwise, and not too many attempts.
                if !self.opts.anywhere && !is_local(peer_tcp.ip()) {
                    self.turned_away += 1;
                    return Ok(None);
                }
                if !self.gate.allow(peer_tcp.ip(), clock::now_us()) {
                    self.turned_away += 1;
                    return Ok(None);
                }
                tcp.set_nodelay(true)?;
                tcp.set_read_timeout(Some(HANDSHAKE_READ))?;
                let until = std::time::Instant::now() + HANDSHAKE_BUDGET;
                let mut ch = tls::handshake_by(tcp, tls::server_conn(&self.tls)?, Some(until))?;
                let mut reader = ControlReader::new();
                reader.until = Some(until);
                let first = reader.read_one(&mut ch.reader)?;
                (ch, peer_tcp, reader, first)
            }
        };
        let seen: Vec<SeenId>;
        // The first message is in: pairing and approval take as long as
        // the person needs (they have their own limits).
        reader.until = None;
        ch.reader.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
        let (version, viewer) = match first {
            Incoming::Pair(PAIR_START, name) => {
                self.pair(&mut ch, &mut reader, &name, peer_tcp)?;
                return Ok(None);
            }
            Incoming::Control(Control::Hello {
                version,
                display_w,
                display_h,
                refresh_hz,
                scale_pct,
                caps,
                mode,
                seen_count,
                seen_by,
            }) => {
                let n = (seen_count as usize).min(MAX_SEEN_BY);
                seen = seen_by[..n].to_vec();
                (
                    version,
                    ViewerHello {
                        display_w,
                        display_h,
                        refresh_hz,
                        scale_pct,
                        caps,
                        mode,
                    },
                )
            }
            // A viewer that doesn't know us looked and left.
            Incoming::Control(Control::Bye) => return Ok(None),
            _ => return Err(invalid("expected Hello")),
        };
        if version != PROTOCOL_VERSION {
            let _ = send_control(
                &ch.writer,
                Control::Reject {
                    reason: REJECT_VERSION,
                },
            );
            return Err(invalid("viewer speaks a different protocol version"));
        }
        let Some(peer) = self.device.peer_with(&ch.peer, ROLE_VIEWER) else {
            let _ = send_control(
                &ch.writer,
                Control::Reject {
                    reason: REJECT_NOT_PAIRED,
                },
            );
            self.event(HostEvent::Refused {
                fingerprint: fingerprint_short(&ch.peer),
                addr: peer_tcp,
            });
            return Ok(None);
        };
        // Results only (v16): this machine's newest session logs, then
        // close. No session, no screen change, no prompt.
        if viewer.caps & crate::protocol::CAP_RESULTS_ONLY != 0 {
            let mut out = Vec::new();
            crate::protocol::encode_results(crate::results::gather().as_bytes(), &mut out);
            let _ = ch.writer.write_all(&out);
            let _ = send_control(&ch.writer, Control::Bye);
            return Ok(None);
        }
        // A test session to start from here (v23): one request, one reply.
        if viewer.caps & crate::protocol::CAP_TEST != 0 {
            let code = match reader.read_one(&mut ch.reader)? {
                Incoming::Control(c @ Control::TestRequest { .. }) => {
                    match (
                        crate::testreq::TestPlan::from_control(&c),
                        &mut self.opts.tests,
                    ) {
                        (Some(plan), start) => {
                            let code = match start {
                                Some(start) => start(&plan, &peer.name),
                                None => crate::protocol::TEST_NOT_ALLOWED,
                            };
                            crate::testreq::record(&plan, &peer.name, code);
                            code
                        }
                        (None, _) => crate::protocol::TEST_FAILED,
                    }
                }
                _ => return Err(invalid("expected a test request")),
            };
            let _ = send_control(&ch.writer, Control::TestReply { code });
            let _ = send_control(&ch.writer, Control::Bye);
            return Ok(None);
        }
        // No loops: not this machine, and not a viewer this machine is
        // already (directly or through others) watching.
        let me = seen_id(&self.device.fingerprint());
        if ch.peer == self.device.fingerprint() || seen.contains(&me) {
            let _ = send_control(
                &ch.writer,
                Control::Reject {
                    reason: REJECT_LOOP,
                },
            );
            self.event(HostEvent::Loop { device: peer.name });
            return Ok(None);
        }
        if let Some(ask) = &mut self.opts.ask {
            if !ask(&peer) {
                let _ = send_control(
                    &ch.writer,
                    Control::Reject {
                        reason: REJECT_DENIED,
                    },
                );
                self.event(HostEvent::Denied { device: peer.name });
                return Ok(None);
            }
        }
        let session_id = new_session_id();
        send_control(
            &ch.writer,
            Control::Welcome {
                version: PROTOCOL_VERSION,
                info,
                udp_port: self.udp.local_addr()?.port(),
                session_id,
                host_os: self.opts.host_os,
                host_caps: self.opts.host_caps,
            },
        )?;
        // For Wake-on-LAN (v20): this machine's adapters, if the app set them.
        let own = crate::wake::own();
        if !own.is_empty() {
            let mut addrs = [crate::wake::WakeAddr::default(); crate::wake::WAKE_MAX];
            for (d, a) in addrs.iter_mut().zip(&own) {
                *d = *a;
            }
            send_control(
                &ch.writer,
                Control::HostWake {
                    count: own.len() as u8,
                    addrs,
                },
            )?;
        }
        let (to_viewer, from_viewer) = media_secrets(&ch.writer, session_id)?;

        let shared = Arc::new(HostShared {
            stop: AtomicBool::new(false),
            connected: AtomicBool::new(true),
            end_why: Mutex::new(String::new()),
            keyframe: AtomicBool::new(true),
            lost_good: AtomicU64::new(0),
            keyframe_requests: AtomicU32::new(0),
            peer: AtomicU64::new(0),
            input_seq: AtomicU32::new(0),
            last_key_us: AtomicU64::new(0),
            input: Mutex::new(InputCounters::default()),
            rejected: AtomicU64::new(0),
            mode_req: AtomicU32::new(0),
            tune: std::array::from_fn(|_| AtomicU32::new(0)),
            frame_cap: AtomicU32::new(0),
            sound_mode: std::sync::atomic::AtomicU8::new(crate::protocol::SOUND_MODE_VIEWER),
            pace_period_ns: AtomicU32::new(0),
            pace_shift_us: std::sync::atomic::AtomicI32::new(0),
            scorecard: viewer.caps & crate::protocol::CAP_SCORECARD != 0,
            trials: viewer.caps & crate::protocol::CAP_TRIALS != 0,
            clip: Arc::new(crate::clipboard::ClipLink::new(Some(frame_writer(
                ch.writer.clone(),
            )))),
            clip_relay: Mutex::new(None),
            loss_ppm: AtomicU32::new(0),
            nacks: AtomicU64::new(0),
            resent: AtomicU64::new(0),
            qos: AtomicU32::new(0),
            keepalives: AtomicU64::new(0),
            audio: Mutex::new(None),
            audio_frames: AtomicU64::new(0),
            audio_resent: AtomicU64::new(0),
            paced: AtomicU64::new(0),
            pace_total: AtomicU64::new(0),
            pace_max: AtomicU64::new(0),
            hurried: AtomicU64::new(0),
            video_rate: AtomicU64::new(0),
        });
        if shared.scorecard {
            crate::scorecard::host_take_test_files(Arc::downgrade(&shared.clip));
        } else if shared.trials {
            crate::phototest::host_take_photos(Arc::downgrade(&shared.clip));
        }
        let mut threads = Vec::new();
        let tx = Arc::new(Mutex::new(VideoTx {
            udp: self.udp.try_clone()?,
            packetiser: Packetiser::default(),
            sealer: Sealer::new(to_viewer, session_id),
            wire: [0; WIRE_MAX],
            marking: None,
            last_send_us: 0,
            pace: crate::pacer::PaceQueue::new(WIRE_MAX),
            avg_rate: 0.0,
            last_frame_us: 0,
            refresh_us: if viewer.refresh_hz > 0 {
                1_000_000 / viewer.refresh_hz as u64
            } else {
                16_667
            },
        }));
        // Sends paced video as it falls due (M5): the frame sender queues,
        // this thread sends the rest of each frame on time.
        {
            let (sh, vtx) = (shared.clone(), tx.clone());
            threads.push(std::thread::spawn(move || {
                while !sh.stop.load(Ordering::Relaxed) && sh.connected.load(Ordering::Relaxed) {
                    let next = {
                        let Some(peer) = unpack_v4(sh.peer.load(Ordering::Relaxed)) else {
                            std::thread::sleep(Duration::from_millis(5));
                            continue;
                        };
                        let mut t = lock(&vtx);
                        let now = clock::now_us();
                        t.send_due(now, peer);
                        t.pace.next_due().map(|d| d.saturating_sub(now))
                    };
                    let wait = next.unwrap_or(2_000).clamp(100, 2_000);
                    std::thread::sleep(Duration::from_micros(wait));
                }
            }));
        }
        // Keep the viewer's radio awake while no video goes (M4 step 4).
        {
            let (sh, vtx) = (shared.clone(), tx.clone());
            let ka = crate::protocol::encode_keepalive(session_id);
            threads.push(std::thread::spawn(move || {
                while !sh.stop.load(Ordering::Relaxed) && sh.connected.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(4));
                    let Some(peer) = unpack_v4(sh.peer.load(Ordering::Relaxed)) else {
                        continue;
                    };
                    let now = clock::now_us();
                    // Never make a frame wait: busy means it's sending.
                    let Ok(mut t) = vtx.try_lock() else {
                        continue;
                    };
                    if now.saturating_sub(t.last_send_us) < crate::protocol::KEEPALIVE_US {
                        continue;
                    }
                    let VideoTx {
                        udp, sealer, wire, ..
                    } = &mut *t;
                    let len = sealer.seal(&ka, wire);
                    let _ = udp.send_to(&wire[..len], peer);
                    t.last_send_us = now;
                    sh.keepalives.fetch_add(1, Ordering::Relaxed);
                }
            }));
        }

        // Control: answer pings, take keyframe requests, notice disconnects.
        let ch_peer = ch.peer;
        let Channel {
            reader: mut tls_in,
            writer: out,
            ..
        } = ch;
        tls_in.set_read_timeout(Some(Duration::from_millis(100)))?;
        let sh = shared.clone();
        let w = out.clone();
        // This machine is now seen by the viewer and by whoever sees it.
        let mut seen_now = vec![seen_id(&ch_peer)];
        for id in seen.iter() {
            if !seen_now.contains(id) && seen_now.len() < MAX_SEEN_BY {
                seen_now.push(*id);
            }
        }
        let device = self.device.clone();
        device.set_seen_by(&seen_now);
        threads.push(std::thread::spawn(move || {
            let mut reader = reader;
            let mut refreshed = clock::now_us();
            // The viewer pings twice a second; silence means it has gone
            // (its Wi-Fi dropped, it slept) without a Bye. Ending the
            // session frees the host for its reconnect (m3f-test11: the
            // host waited forever and the viewer's reconnect timed out).
            let mut heard = clock::now_us();
            while !sh.stop.load(Ordering::Relaxed) {
                let mut pong = None;
                let mut got = false;
                let r = reader.read(&mut tls_in, |m| {
                    got = true;
                    match m {
                        Message::Control(Control::Ping { seq, client_ts }) => {
                            pong = Some(Control::Pong {
                                seq,
                                client_ts,
                                host_ts: clock::now_us(),
                            });
                        }
                        Message::Control(Control::KeyframeRequest) => {
                            sh.keyframe_requests.fetch_add(1, Ordering::Relaxed);
                            sh.keyframe.store(true, Ordering::Relaxed);
                        }
                        Message::Control(Control::LostFrames { good_capture_us }) => {
                            sh.lost_good
                                .store(good_capture_us.saturating_add(1), Ordering::Relaxed);
                        }
                        Message::Control(Control::ReceiverReport { expected, missing }) => {
                            // Up fast, down slowly: FEC follows a worsening
                            // link at once and relaxes over a few seconds.
                            // A report of more missing than expected is
                            // nonsense; and FEC never plans for more than
                            // 15 % loss: past that the link is full, and
                            // more parity only fills it further.
                            if expected > 0 && missing <= expected {
                                let now = (missing as f64 / expected as f64 * 1e6).min(150_000.0);
                                let old = sh.loss_ppm.load(Ordering::Relaxed) as f64;
                                let w = if now > old { 0.5 } else { 0.1 };
                                let v = old + (now - old) * w;
                                sh.loss_ppm.store(v as u32, Ordering::Relaxed);
                            }
                        }
                        Message::Control(Control::SetMode { mode, allow_444 }) => {
                            let v = 1 << 16 | (allow_444 as u32) << 8 | mode as u32;
                            sh.mode_req.store(v, Ordering::Relaxed);
                        }
                        Message::Control(Control::FrameCap { hz }) => {
                            sh.frame_cap.store(hz as u32 + 1, Ordering::Relaxed);
                        }
                        Message::Control(Control::Sound { mode }) => {
                            sh.sound_mode.store(mode, Ordering::Relaxed);
                        }
                        Message::Control(Control::Pace {
                            period_ns,
                            shift_us,
                        }) => {
                            sh.pace_period_ns.store(period_ns, Ordering::Relaxed);
                            let s = shift_us.clamp(-20_000, 20_000);
                            sh.pace_shift_us.fetch_add(s, Ordering::Relaxed);
                        }
                        Message::Control(Control::Tune { key, value }) => {
                            if let Some(t) = sh.tune.get(key as usize) {
                                t.store(value.saturating_add(1), Ordering::Relaxed);
                            }
                            if sh.scorecard && key == crate::protocol::TUNE_FILE_TEST_MB {
                                crate::scorecard::host_send_test_file(sh.clip.clone(), value);
                            }
                        }
                        Message::Control(Control::VideoRate { bits_per_s }) => {
                            sh.video_rate
                                .store(bits_per_s as u64 + 1, Ordering::Relaxed);
                        }
                        Message::Clip(_)
                        | Message::FileData(_)
                        | Message::FileCancel(_)
                        | Message::FileRequest(_)
                        | Message::FileRate(_) => {
                            let relay = lock(&sh.clip_relay);
                            if let Some(to) = relay.as_ref().filter(|_| !sh.scorecard && !sh.trials)
                            {
                                let mut f = Vec::new();
                                if crate::clipboard::encode_message(&m, &mut f) {
                                    to(&f);
                                }
                            } else {
                                drop(relay);
                                sh.clip.on_message(&m);
                            }
                        }
                        Message::Control(Control::Bye) => {
                            return Err(io::ErrorKind::ConnectionAborted.into())
                        }
                        _ => {}
                    }
                    Ok(())
                });
                if !matches!(r, Ok(true)) {
                    *lock(&sh.end_why) = end_why(&r);
                    break;
                }
                let now = clock::now_us();
                if got {
                    heard = now;
                } else if now.saturating_sub(heard) > VIEWER_SILENCE_US {
                    *lock(&sh.end_why) = format!(
                        "nothing heard from the viewer for {} s",
                        VIEWER_SILENCE_US / 1_000_000
                    );
                    break;
                }
                if let Some(p) = pong {
                    if let Err(e) = send_control(&w, p) {
                        *lock(&sh.end_why) = format!("sending to the viewer failed: {e}");
                        break;
                    }
                }
                if clock::now_us().saturating_sub(refreshed) > 3_000_000 {
                    device.set_seen_by(&seen_now);
                    refreshed = clock::now_us();
                }
            }
            device.set_seen_by(&[]);
            let _ = send_control(&w, Control::Bye);
            sh.connected.store(false, Ordering::Relaxed);
        }));

        // UDP from the viewer: punches (where to send video) and input. Only
        // datagrams sealed with this session's viewer key get past `open`.
        let udp = self.udp.try_clone()?;
        udp.set_read_timeout(Some(Duration::from_millis(100)))?;
        let client_ip = peer_tcp.ip();
        let sh = shared.clone();
        let keys_at = shared.clone();
        let mut sink = on_input;
        let mut on_input: InputSink = Box::new(move |a| {
            if a.is_typing() {
                keys_at
                    .last_key_us
                    .store(clock::now_us(), Ordering::Relaxed);
            }
            sink(a)
        });
        let vtx = tx.clone();
        threads.push(std::thread::spawn(move || {
            let mut buf = [0u8; WIRE_MAX + 64];
            let mut opener = Opener::new(from_viewer, session_id);
            let mut applier = InputApplier::new();
            while !sh.stop.load(Ordering::Relaxed) && sh.connected.load(Ordering::Relaxed) {
                let Ok((n, from)) = udp.recv_from(&mut buf) else {
                    continue;
                };
                let (SocketAddr::V4(v4), true) = (from, from.ip() == client_ip) else {
                    continue;
                };
                let Ok(d) = opener.open(&mut buf[..n]) else {
                    let s = opener.stats;
                    sh.rejected.store(s.bad + s.replayed, Ordering::Relaxed);
                    continue;
                };
                if decode_punch(d) == Some(session_id) {
                    let packed = pack_v4(v4);
                    if sh.peer.swap(packed, Ordering::Relaxed) != packed {
                        // New destination: it needs a fresh IDR, and the
                        // video's marking follows it.
                        sh.keyframe.store(true, Ordering::Relaxed);
                        let mut t = lock(&vtx);
                        t.marking = None;
                        let m = crate::qos::mark(&t.udp, crate::qos::Class::Video, v4);
                        sh.qos.store(m.state as u32, Ordering::Relaxed);
                        t.marking = Some(m);
                    }
                } else if let Some((first, count)) = crate::audio::decode_nack(d) {
                    // Sound frames asked for again (M4b).
                    if let Some(peer) = unpack_v4(sh.peer.load(Ordering::Relaxed)) {
                        let mut a = lock(&sh.audio);
                        if let Some(s) = a.as_mut() {
                            for q in 0..count.min(32) as u32 {
                                let Some(d) = s.resend(first.wrapping_add(q)) else {
                                    continue;
                                };
                                let mut t = lock(&vtx);
                                let VideoTx {
                                    udp, sealer, wire, ..
                                } = &mut *t;
                                let len = sealer.seal(d, wire);
                                let _ = udp.send_to(&wire[..len], peer);
                                t.last_send_us = clock::now_us();
                                sh.audio_resent.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                } else if let Some(nk) = crate::protocol::Nack::decode(d) {
                    // Resend at once, from here: the frame sender may be
                    // idle (a still screen) for a long time.
                    let peer = unpack_v4(sh.peer.load(Ordering::Relaxed));
                    if let (true, Some(peer)) = (nk.session_id == session_id, peer) {
                        let mut t = lock(&vtx);
                        let VideoTx {
                            udp,
                            packetiser,
                            sealer,
                            wire,
                            ..
                        } = &mut *t;
                        let n = packetiser
                            .resend(nk.frame_id, nk.indices(), clock::now_us(), |pkt| {
                                let len = sealer.seal(pkt, wire);
                                udp.send_to(&wire[..len], peer).map(|_| ())
                            })
                            .unwrap_or(0);
                        t.last_send_us = clock::now_us();
                        sh.nacks.fetch_add(1, Ordering::Relaxed);
                        sh.resent.fetch_add(n as u64, Ordering::Relaxed);
                    }
                } else if let Some(p) = InputPacket::decode(d) {
                    if p.session_id == session_id && applier.apply(&p, &mut on_input) {
                        sh.input_seq.store(applier.applied_seq, Ordering::Release);
                    }
                    *lock(&sh.input) = applier.counters;
                }
            }
            applier.release_all(&mut on_input);
            *lock(&sh.input) = applier.counters;
        }));

        Ok(Some(HostSession {
            shared,
            out,
            tx,
            counters: HostCounters::default(),
            cursor_buf: Vec::with_capacity(FRAME_MAX),
            peer_tcp,
            peer_name: peer.name,
            viewer,
            threads,
        }))
    }

    /// Host side of PIN pairing (after the viewer's `PAIR_START`).
    fn pair(
        &mut self,
        ch: &mut Channel,
        reader: &mut ControlReader,
        name: &[u8],
        addr: SocketAddr,
    ) -> io::Result<()> {
        let device = clean_name(&String::from_utf8_lossy(name));
        let reject = |ch: &Channel, reason| {
            let _ = send_control(&ch.writer, Control::Reject { reason });
        };
        if self.pins.locked() {
            reject(ch, REJECT_PAIRING_LOCKED);
            self.event(HostEvent::PairingLocked);
            return Ok(());
        }
        let now = clock::now_us();
        let (pin, new) = self.pins.for_request(now);
        self.event(HostEvent::PairingPin {
            device: device.clone(),
            pin,
            new,
            addr,
        });
        send_pair(&ch.writer, PAIR_READY, self.device.name.as_bytes())?;
        // The viewer's user is typing the PIN.
        let wait = self.pins.remaining_us(now).max(1_000_000);
        ch.reader
            .set_read_timeout(Some(Duration::from_micros(wait)))?;
        let theirs = match reader.read_one(&mut ch.reader)? {
            Incoming::Pair(PAIR_PAKE, m) => m,
            Incoming::Control(Control::Bye) => return Ok(()), // cancelled
            _ => return Err(invalid("expected a pairing message")),
        };
        ch.reader.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
        // Counted before anything is computed or sent.
        let Some(pin) = self.pins.begin_attempt(clock::now_us()) else {
            reject(ch, REJECT_WRONG_PIN);
            self.event(HostEvent::WrongPin { device, left: 0 });
            return Ok(());
        };
        let (pake, ours) = pairing::start(true, &pin, &ch.peer, &self.device.fingerprint());
        send_pair(&ch.writer, PAIR_PAKE, &ours)?;
        let mut binding = [0u8; 32];
        ch.writer.export(pairing::EXPORT_LABEL, &[], &mut binding)?;
        let confirm = pake.finish(&theirs, &binding);
        let mac = match reader.read_one(&mut ch.reader)? {
            Incoming::Pair(PAIR_CONFIRM, m) => m,
            _ => return Err(invalid("expected a pairing message")),
        };
        let Some(c) = confirm.filter(|c| c.verify(false, &mac)) else {
            let locked = self.pins.locked();
            reject(
                ch,
                if locked {
                    REJECT_PAIRING_LOCKED
                } else {
                    REJECT_WRONG_PIN
                },
            );
            let left = self.pins.left_for_pin();
            self.event(HostEvent::WrongPin { device, left });
            if locked {
                self.event(HostEvent::PairingLocked);
            }
            return Ok(());
        };
        self.pins.succeeded();
        // Both ways (ADR 0039): the PIN shown here, typed there, shows both
        // machines are the user's; the viewer may view this one, and this
        // one may view it.
        self.device
            .add_peer(ch.peer, &device, ROLE_VIEWER | ROLE_HOST)?;
        send_pair(&ch.writer, PAIR_CONFIRM, &c.mac(true))?;
        self.event(HostEvent::Paired { device });
        // Let the viewer read our confirmation before we close.
        let _ = reader.read_one(&mut ch.reader);
        Ok(())
    }
}

impl HostSession {
    /// False once the viewer has gone (Bye, TCP closed or error).
    pub fn connected(&self) -> bool {
        self.shared.connected.load(Ordering::Relaxed)
    }

    /// True once the viewer's UDP address is known (frames are being delivered).
    pub fn streaming(&self) -> bool {
        self.shared.peer.load(Ordering::Relaxed) != 0
    }

    /// Takes a pending keyframe request (viewer asked, or a new UDP peer).
    pub fn take_keyframe_request(&self) -> bool {
        self.shared.keyframe.swap(false, Ordering::Relaxed)
    }

    /// The viewer lost every frame captured after this (its last good
    /// one's capture time, µs; `LostFrames`, v20), if it said so since the
    /// last call. Recover without a keyframe if the encoder can.
    /// Why the viewer's connection ended, when it wasn't a goodbye (for
    /// the results; `None` while it lasts or after a Bye).
    pub fn end_reason(&self) -> Option<String> {
        let w = lock(&self.shared.end_why).clone();
        (!w.is_empty() && w != GOODBYE).then_some(w)
    }

    pub fn take_lost_frames(&self) -> Option<u64> {
        match self.shared.lost_good.swap(0, Ordering::Relaxed) {
            0 => None,
            v => Some(v - 1),
        }
    }

    /// A view-mode change the viewer asked for: `(mode, allow_444)`.
    /// The viewer's trial value for `TUNE_*` `key`, if it sent one (the host
    /// uses it only in a scorecard session).
    pub fn tuned(&self, key: u8) -> Option<u32> {
        match self.shared.tune.get(key as usize)?.load(Ordering::Relaxed) {
            0 => None,
            v => Some(v - 1),
        }
    }

    pub fn take_mode_request(&self) -> Option<(u8, bool)> {
        let v = self.shared.mode_req.swap(0, Ordering::Relaxed);
        (v != 0).then_some((v as u8, (v >> 8) & 1 != 0))
    }

    /// Tells the viewer the stream changes (size, chroma, mode) from the next
    /// IDR on. Send it, then encode the new stream starting with an IDR.
    pub fn send_stream_change(&mut self, info: StreamInfo) -> io::Result<()> {
        send_control(&self.out, Control::StreamChange { info })
    }

    /// The viewer's refresh period (ns), if it sent one (`Pace`).
    pub fn pace_period_ns(&self) -> Option<u32> {
        Some(self.shared.pace_period_ns.load(Ordering::Relaxed)).filter(|&p| p > 0)
    }

    /// The send shift the viewer asked for since the last call (µs).
    pub fn take_pace_shift(&self) -> i32 {
        self.shared.pace_shift_us.swap(0, Ordering::Relaxed)
    }

    /// The viewer's frame-rate cap (frames a second), if it set one.
    pub fn frame_cap(&self) -> Option<u32> {
        match self.shared.frame_cap.load(Ordering::Relaxed) {
            0 | 1 => None,
            v => Some(v - 1),
        }
    }

    /// When the viewer last pressed or let go of a key (µs; 0 never).
    pub fn last_key_us(&self) -> u64 {
        self.shared.last_key_us.load(Ordering::Relaxed)
    }

    /// Latest input packet applied (stamp it on the next captured frame).
    pub fn input_seq(&self) -> u32 {
        self.shared.input_seq.load(Ordering::Acquire)
    }

    /// Seals and sends one encoded frame. Returns `Ok(false)` (and sends
    /// nothing) while the viewer's UDP address is still unknown.
    pub fn send_frame(&mut self, f: &OutFrame, data: &[u8]) -> io::Result<bool> {
        let Some(peer) = unpack_v4(self.shared.peer.load(Ordering::Relaxed)) else {
            return Ok(false);
        };
        let c = &mut self.counters;
        let mut t = lock(&self.tx);
        t.last_send_us = clock::now_us();
        // FEC sized to the loss the viewer reports (M4).
        t.packetiser.fec_loss = self.shared.loss_ppm.load(Ordering::Relaxed) as f32 / 1e6;
        // Pacing (M5): spread over at most half the viewer's refresh, never
        // slower than 4x the recent average; what's left of the previous
        // frame goes now.
        let now = clock::now_us();
        if let Some(prev) = (t.last_frame_us > 0).then_some(t.last_frame_us) {
            let dt = now.saturating_sub(prev).clamp(1_000, 1_000_000) as f64;
            t.avg_rate += (data.len() as f64 / dt - t.avg_rate) * 0.1;
        }
        t.last_frame_us = now;
        if t.pace.hurry(now) > 0 {
            self.shared.hurried.fetch_add(1, Ordering::Relaxed);
        }
        let rate = crate::pacer::rate(data.len(), t.refresh_us, t.avg_rate);
        let VideoTx {
            udp,
            packetiser,
            sealer,
            wire,
            pace,
            ..
        } = &mut *t;
        let mut due = now as f64;
        let mut sent = 0u64;
        let n = packetiser.send_frame(f, data, now, |pkt| {
            let len = sealer.seal(pkt, wire);
            c.bytes_sent += len as u64;
            sent += 1;
            let queued = pace.push(&wire[..len], due as u64);
            due += len as f64 / rate;
            if queued {
                Ok(())
            } else {
                // The queue is full (a frame of more than `pacer::SLOTS`
                // datagrams): what's waiting goes first, in order, then
                // this one. Sending it ahead put it more than the viewer's
                // replay window past the waiting ones, which were then
                // refused as replays (a 2.2 MB still picture in 4:4:4:
                // 15,360 refused, the frame lost, never sharp).
                while let Some(d) = pace.front_due(u64::MAX) {
                    let _ = udp.send_to(d, peer);
                    pace.pop();
                }
                udp.send_to(&wire[..len], peer).map(|_| ())
            }
        })?;
        // The first datagrams are due now: send them before returning, so
        // pacing never delays the start of a frame.
        t.send_due(clock::now_us(), peer);
        let spread = (due as u64).saturating_sub(now);
        self.shared.paced.fetch_add(1, Ordering::Relaxed);
        self.shared.pace_total.fetch_add(spread, Ordering::Relaxed);
        self.shared.pace_max.fetch_max(spread, Ordering::Relaxed);
        c.packets_sent += sent;
        c.parity_packets += sent - n as u64;
        c.frames_sent += 1;
        Ok(true)
    }

    /// Sends a new pointer shape (call when it changes).
    pub fn send_cursor(&mut self, shape: &CursorShape) -> io::Result<()> {
        self.cursor_buf.clear();
        if !shape.encode(&mut self.cursor_buf) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "bad cursor"));
        }
        self.out.write_all(&self.cursor_buf)
    }

    /// Tells the viewer about a condition (`protocol::NOTICE_*`; `NOTICE_NONE` clears it).
    pub fn send_notice(&mut self, code: u8) -> io::Result<()> {
        send_control(&self.out, Control::HostNotice { code })
    }

    /// `captured`: hidden and held by an app (a game); see `Control::CursorVisible`.
    pub fn send_cursor_visible(&mut self, visible: bool, captured: bool) -> io::Result<()> {
        send_control(&self.out, Control::CursorVisible { visible, captured })
    }

    /// Sends text now, or offers a picture (`CLIP_PNG`); a newer copy
    /// replaces what's still waiting. M5c.
    pub fn send_clipboard(&self, item: crate::clipboard::ClipItem) {
        self.shared.clip.send_item(item);
    }

    /// Offers copies of these files and folders (sent if pasted). M5c.
    pub fn send_files(&self, paths: Vec<std::path::PathBuf>) {
        self.shared.clip.send_files(paths);
    }

    /// Text from the other side, once.
    pub fn take_clipboard(&self) -> Option<crate::clipboard::ClipItem> {
        self.shared.clip.take_item()
    }

    /// A new offer (a picture or files) from the other side, once.
    pub fn take_offer(&self) -> Option<crate::clipboard::Offer> {
        self.shared.clip.take_offer()
    }

    /// Pasted: fetches offer `id` (call until it isn't `Pending`).
    pub fn fetch(&self, id: u32) -> crate::clipboard::FetchState {
        self.shared.clip.fetch(id)
    }

    /// The clipboard link itself, for a clipboard thread of the app's own.
    pub fn clip_link(&self) -> Arc<crate::clipboard::ClipLink> {
        self.shared.clip.clone()
    }

    /// Accept files from the other side into `dir` (`None`, the default:
    /// refuse them).
    pub fn set_file_dir(&self, dir: Option<std::path::PathBuf>) {
        self.shared.clip.set_file_dir(dir);
    }

    pub fn clip_progress(&self) -> crate::clipboard::ClipProgress {
        self.shared.clip.progress()
    }

    /// Passes the viewer's clipboard messages to `to` (a clipboard helper
    /// running as the signed-in user, ADR 0017) instead of this session's
    /// own link; `None` stops.
    pub fn relay_clipboard(&self, to: Option<crate::clipboard::FrameWriter>) {
        *lock(&self.shared.clip_relay) = to;
    }

    /// Sends a clipboard message from that helper to the viewer, unchanged.
    /// Refused (false) unless it's exactly one clipboard message.
    pub fn send_clip_frame(&self, frame: &[u8]) -> bool {
        is_clip_frame(frame) && self.out.write_all(frame).is_ok()
    }

    /// `send_clip_frame` for another thread: a clipboard helper's file data
    /// then goes straight to the connection, never queued with the video
    /// (m5c-test9: a frame waited 58 ms behind a file chunk).
    pub fn clip_sender(&self) -> crate::clipboard::FrameWriter {
        let out = self.out.clone();
        Box::new(move |f: &[u8]| is_clip_frame(f) && out.write_all(f).is_ok())
    }

    /// The viewer's latest video limit, once each time it sends one (M5):
    /// `Some(0)` no limit, `Some(bits_per_s)`. The encoder applies it,
    /// never above its own setting.
    pub fn take_video_rate(&self) -> Option<u32> {
        match self.shared.video_rate.swap(0, Ordering::Relaxed) {
            0 => None,
            v => Some((v - 1) as u32),
        }
    }

    /// For the sound capture thread (M4b).
    pub fn audio_out(&self) -> AudioOut {
        AudioOut {
            sh: self.shared.clone(),
            tx: self.tx.clone(),
        }
    }

    pub fn counters(&self) -> HostCounters {
        HostCounters {
            keyframe_requests: self.shared.keyframe_requests.load(Ordering::Relaxed),
            input: *lock(&self.shared.input),
            rejected_datagrams: self.shared.rejected.load(Ordering::Relaxed),
            loss_ppm: self.shared.loss_ppm.load(Ordering::Relaxed),
            nacks: self.shared.nacks.load(Ordering::Relaxed),
            packets_resent: self.shared.resent.load(Ordering::Relaxed),
            qos: self.shared.qos.load(Ordering::Relaxed),
            keepalives: self.shared.keepalives.load(Ordering::Relaxed),
            audio_frames: self.shared.audio_frames.load(Ordering::Relaxed),
            audio_resent: self.shared.audio_resent.load(Ordering::Relaxed),
            paced_frames: self.shared.paced.load(Ordering::Relaxed),
            pace_us_total: self.shared.pace_total.load(Ordering::Relaxed),
            pace_us_max: self.shared.pace_max.load(Ordering::Relaxed),
            hurried_frames: self.shared.hurried.load(Ordering::Relaxed),
            ..self.counters
        }
    }
}

impl Drop for HostSession {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

// ---------------------------------------------------------------------------
// Client -> consumer frame queue

/// Per-frame metadata handed to the consumer. All `*_us` are local-clock except
/// `capture_ts_us` (host clock; see [`Client::host_to_local`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(C)]
pub struct LiveFrameMeta {
    pub frame_id: u32,
    pub flags: u8,
    pub packets: u16,
    pub encode_us: u32,
    /// Latest input packet the host had applied at capture (0 = none).
    pub input_seq: u32,
    pub capture_ts_us: u64,
    pub first_packet_us: u64,
    pub last_packet_us: u64,
    /// When the frame entered the consumer queue.
    pub queued_us: u64,
}

/// Frames waiting for the decoder. Every one is needed (each refers to the
/// one before), so a full queue throws them all away and waits for a
/// keyframe: 8 (~50 ms at 165 fps) overflowed 21 times in m5-test29's 4:4:4
/// session (decode p50 3.8 ms, queue max 57 ms) and whole card animations
/// went missing. 32 is ~190 ms at 165 fps; slots grow only to the largest
/// frame each has held.
const QUEUE_LEN: usize = 32;

struct QueuedFrame {
    meta: LiveFrameMeta,
    data: Vec<u8>,
}

/// Single-producer single-consumer ring of preallocated frame buffers. The
/// mutex/condvar only park an idle consumer; data hand-off is lock-free.
struct FrameQueue {
    slots: Box<[UnsafeCell<QueuedFrame>]>,
    head: AtomicUsize, // next to consume
    tail: AtomicUsize, // next to fill
    park: Mutex<()>,
    cv: Condvar,
}

// SAFETY: slot `i` is written only by the producer while `i` is outside
// [head, tail), and read only by the consumer while inside it.
unsafe impl Sync for FrameQueue {}

impl FrameQueue {
    fn new() -> Self {
        Self {
            slots: (0..QUEUE_LEN)
                .map(|_| {
                    UnsafeCell::new(QueuedFrame {
                        meta: LiveFrameMeta::default(),
                        data: Vec::with_capacity(1 << 20),
                    })
                })
                .collect(),
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            park: Mutex::new(()),
            cv: Condvar::new(),
        }
    }

    /// Producer. False if full (the frame is dropped).
    fn push(&self, meta: LiveFrameMeta, data: &[u8]) -> bool {
        let tail = self.tail.load(Ordering::Relaxed);
        if tail - self.head.load(Ordering::Acquire) == QUEUE_LEN {
            return false;
        }
        // SAFETY: see `unsafe impl Sync`.
        let slot = unsafe { &mut *self.slots[tail % QUEUE_LEN].get() };
        slot.meta = meta;
        slot.data.clear();
        slot.data.extend_from_slice(data); // grows only past the largest frame so far
        self.tail.store(tail + 1, Ordering::Release);
        let _g = lock(&self.park);
        self.cv.notify_one();
        true
    }

    /// Consumer: waits up to `timeout` for the front frame (left in place
    /// until [`Self::pop`]).
    fn front(&self, timeout: Duration, alive: &AtomicBool) -> Option<&QueuedFrame> {
        let ready = |q: &Self| q.head.load(Ordering::Relaxed) != q.tail.load(Ordering::Acquire);
        if !ready(self) {
            let g = lock(&self.park);
            if !ready(self) && alive.load(Ordering::Relaxed) {
                let _ = self.cv.wait_timeout(g, timeout);
            }
        }
        if !ready(self) {
            return None;
        }
        let head = self.head.load(Ordering::Relaxed);
        // SAFETY: see `unsafe impl Sync`.
        Some(unsafe { &*self.slots[head % QUEUE_LEN].get() })
    }

    fn pop(&self) {
        let head = self.head.load(Ordering::Relaxed);
        if head != self.tail.load(Ordering::Acquire) {
            self.head.store(head + 1, Ordering::Release);
        }
    }

    fn wake(&self) {
        let _g = lock(&self.park);
        self.cv.notify_all();
    }
}

// ---------------------------------------------------------------------------
// Client

/// Why `Client::connect` failed. `repr(i32)` for the C ABI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum ConnectError {
    /// Host name didn't resolve to an IPv4 address.
    Resolve = 1,
    /// TCP connect failed (refused, unreachable, timed out).
    Connect = 2,
    /// Connected but the handshake failed.
    Handshake = 3,
    /// Host speaks a different protocol version.
    Version = 4,
    /// Couldn't create the UDP socket.
    Socket = 5,
    /// We haven't paired with this host (or it has forgotten us): pair first.
    NotPaired = 6,
    /// The host refused (its user said no, or it's busy).
    Refused = 7,
    /// Pairing: wrong or expired PIN.
    WrongPin = 8,
    /// Pairing: too many wrong PINs; restart the host to pair.
    PairingLocked = 9,
    /// This device's identity couldn't be loaded, created or saved.
    Identity = 10,
    /// The host is this machine, or already sees it: it would loop.
    Loop = 11,
    /// The host is in a session with another viewer.
    Busy = 12,
}

/// What the last failed handshake said (for the message: m5-test74's
/// "the handshake failed" to the Mac said nothing more).
static HANDSHAKE_WHY: Mutex<String> = Mutex::new(String::new());

fn hs_err(e: impl std::fmt::Display) -> ConnectError {
    *lock(&HANDSHAKE_WHY) = e.to_string();
    ConnectError::Handshake
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            ConnectError::Resolve => "host name did not resolve to an IPv4 address",
            ConnectError::Connect => {
                "could not connect (is the host running and allowed through its firewall?)"
            }
            ConnectError::Handshake => {
                let why = lock(&HANDSHAKE_WHY).clone();
                return if why.is_empty() {
                    f.write_str("connected, but the handshake failed")
                } else {
                    write!(f, "connected, but the handshake failed ({why})")
                };
            }
            ConnectError::Version => "it runs a different version of Glass: install the same build on both (on a PC with the Glass service, also update the service: Settings > Unattended access)",
            ConnectError::Socket => "could not open a UDP socket",
            ConnectError::NotPaired => "not paired with this host (pair with its PIN first)",
            ConnectError::Refused => "the host refused the connection",
            ConnectError::Busy => {
                "it's already showing its screen to another device: disconnect that one first"
            }
            ConnectError::WrongPin => "wrong or expired PIN",
            ConnectError::PairingLocked => {
                "too many wrong PINs: restart Glass on the host to pair again"
            }
            ConnectError::Identity => "could not load or save this device's identity",
            ConnectError::Loop => {
                "that would make a loop: the host is this machine, or it's already viewing this machine (directly or through another one)"
            }
        })
    }
}

impl std::error::Error for ConnectError {}

/// Client-side counters and clock state, safe to read from any thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(C)]
pub struct ClientStats {
    pub rx: ReassemblyStats,
    /// Complete frames dropped because the consumer queue was full.
    pub queue_full: u64,
    pub keyframe_requests: u32,
    pub connected: bool,
    pub clock_valid: bool,
    /// `host clock - local clock`, µs (valid when `clock_valid`).
    pub clock_offset_us: i64,
    /// RTT of the sample behind the offset (error bound ±rtt/2), and the latest.
    pub clock_rtt_us: u32,
    pub last_rtt_us: u32,
    /// Input events (keys, buttons, scrolls) and datagrams sent.
    pub input_events: u64,
    pub input_packets: u64,
    /// Latest `HostNotice` code (`protocol::NOTICE_*`), 0 = none.
    pub host_notice: u8,
    /// UDP datagrams that failed authentication / were replays.
    pub crypto_bad: u64,
    pub crypto_replayed: u64,
    /// Input marking (`qos::QOS_*`) and keep-awakes sent (M4 step 4).
    pub qos: u32,
    pub keepalives: u64,
    /// Rate control (M5): the video limit now (bits/s, 0 = none), times it
    /// backed off, and the lowest limit set.
    pub video_limit_bps: u32,
    pub video_backoffs: u32,
    pub video_lowest_bps: u32,
}

/// The host's pointer as last reported. `generation` changes on every update.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(C)]
pub struct CursorInfo {
    pub generation: u32,
    pub visible: bool,
    /// 0 until the host has sent a shape.
    pub width: u16,
    pub height: u16,
    pub hot_x: u16,
    pub hot_y: u16,
    /// Hidden and held by an app on the host (a game turning its view by
    /// mouse movement): the viewer can switch to relative movement.
    pub captured: bool,
}

#[derive(Default)]
struct CursorState {
    info: CursorInfo,
    rgba: Vec<u8>,
}

#[derive(Default)]
struct AtomicRx {
    v: [AtomicU64; 20],
}

impl AtomicRx {
    fn store(&self, s: &ReassemblyStats) {
        let a = [
            s.packets,
            s.bytes,
            s.duplicates,
            s.late,
            s.bad,
            s.frames,
            s.frames_lost,
            s.frames_skipped,
            s.recovered,
            s.frames_recovered,
            s.data_expected,
            s.data_missing,
            s.nacks,
            s.resent,
            s.frames_nacked,
            s.recoveries,
            s.recovery_us_total,
            s.recovery_us_max,
            s.asked_completed,
            s.pause_waits,
        ];
        for (slot, v) in self.v.iter().zip(a) {
            slot.store(v, Ordering::Relaxed);
        }
    }

    fn load(&self) -> ReassemblyStats {
        let l = |i: usize| self.v[i].load(Ordering::Relaxed);
        ReassemblyStats {
            packets: l(0),
            bytes: l(1),
            duplicates: l(2),
            late: l(3),
            bad: l(4),
            frames: l(5),
            frames_lost: l(6),
            frames_skipped: l(7),
            recovered: l(8),
            frames_recovered: l(9),
            data_expected: l(10),
            data_missing: l(11),
            nacks: l(12),
            resent: l(13),
            frames_nacked: l(14),
            recoveries: l(15),
            recovery_us_total: l(16),
            recovery_us_max: l(17),
            asked_completed: l(18),
            pause_waits: l(19),
        }
    }
}

/// Input side of the client: builds datagrams, seals them and sends them on
/// the media socket. Shared by the UI thread (events), the control thread
/// (heartbeats) and the receiver (punches).
struct InputTx {
    sender: InputSender,
    udp: UdpSocket,
    dest: SocketAddrV4,
    sealer: Sealer,
    punch: [u8; PUNCH_SIZE],
    plain: [u8; MAX_INPUT_DATAGRAM],
    wire: [u8; WIRE_MAX],
    packets: u64,
    active: bool, // any input yet (no heartbeats before the first event)
    session_id: u32,
    nack: [u8; crate::protocol::NACK_HEADER + 2 * crate::protocol::NACK_MAX],
    /// When anything was last sent (µs), for the keep-awakes.
    last_send_us: u64,
    /// Input marked as voice (M4 step 4).
    marking: crate::qos::Marking,
    keepalives: u64,
}

impl InputTx {
    fn flush(&mut self, now: u64) {
        let (n, _) = self.sender.build(now, &mut self.plain);
        let len = self.sealer.seal(&self.plain[..n], &mut self.wire);
        let _ = self.udp.send_to(&self.wire[..len], self.dest);
        self.packets += 1;
        self.active = true;
        self.last_send_us = now;
    }

    /// Asks the host for sound frames again (M4b).
    fn send_audio_nack(&mut self, first: u32, count: u8) {
        let b = crate::audio::encode_nack(first, count);
        let len = self.sealer.seal(&b, &mut self.wire);
        let _ = self.udp.send_to(&self.wire[..len], self.dest);
        self.last_send_us = clock::now_us();
    }

    /// Asks the host for packets of a frame again (M4).
    fn send_nack(&mut self, frame_id: u32, indices: &[u16]) {
        let n = crate::protocol::Nack::encode(self.session_id, frame_id, indices, &mut self.nack);
        let len = self.sealer.seal(&self.nack[..n], &mut self.wire);
        let _ = self.udp.send_to(&self.wire[..len], self.dest);
        self.last_send_us = clock::now_us();
    }

    fn send_punch(&mut self) {
        let len = self.sealer.seal(&self.punch, &mut self.wire);
        let _ = self.udp.send_to(&self.wire[..len], self.dest);
        self.last_send_us = clock::now_us();
    }
}

struct ClientShared {
    /// The host recovers from loss without a keyframe (`HOST_CAP_RFI`).
    rfi: bool,
    /// `LostFrames` to send: last good capture time + 1 (0 none).
    lost_good: AtomicU64,
    /// Losses recovered without a keyframe.
    rfi_recoveries: AtomicU64,
    /// A scorecard trial's values for this viewer's own settings
    /// (`TUNE_FILE_CUT`, `TUNE_SOUND_LOW`): value + 1, 0 = the default.
    trials: [AtomicU32; crate::protocol::TUNE_KEYS as usize],
    /// Where `HostWake` is kept: this device, the host's fingerprint and
    /// address.
    wake_to: (Arc<Device>, Fingerprint, Ipv4Addr),
    stop: AtomicBool,
    connected: AtomicBool,
    /// The host said Bye: it ended the session on purpose (End session,
    /// stopped sharing), as opposed to the connection dropping (its agent
    /// restarted, the network went) — the viewer reconnects only then.
    host_bye: AtomicBool,
    /// Why the control connection ended, for the results ("" not yet).
    end_why: Mutex<String>,
    want_keyframe: AtomicBool,
    keyframe_requests: AtomicU32,
    queue_full: AtomicU64,
    rx: AtomicRx,
    crypto_bad: AtomicU64,
    crypto_replayed: AtomicU64,
    clock_valid: AtomicBool,
    clock_offset: AtomicI64,
    /// The video frames' network time since the file-speed steering last
    /// looked (µs; lowest and highest; IDRs left out, they're big).
    frame_lo: AtomicU32,
    frame_hi: AtomicU32,
    frame_sum: AtomicU64,
    frame_n: AtomicU32,
    /// Wi-Fi spikes so far (M4 step 5), published about once a second.
    spikes: Mutex<crate::spikes::SpikeSummary>,
    /// First-packet network time of the frames since the rate controller
    /// last looked (µs, sum and count), and its state (M5).
    rate_sum: AtomicU64,
    rate_n: AtomicU32,
    video_limit: AtomicU32,
    /// Auto colour (a trial, `colourauto`): on, its choice (4:4:4), how
    /// often it switched, and the view and 4:4:4 permission the app last
    /// sent (a switch re-sends them).
    colour_auto: AtomicBool,
    auto_full: AtomicBool,
    colour_switches: AtomicU32,
    app_mode: std::sync::atomic::AtomicU8,
    app_allow_444: AtomicBool,
    video_backoffs: AtomicU32,
    video_lowest: AtomicU32,
    /// Sound (M4b): the ring the output device reads, once sound comes,
    /// and what the receiver did.
    audio_ring: Mutex<Option<Arc<crate::audio::PcmRing>>>,
    audio_stats: Mutex<crate::audio::AudioStats>,
    /// "Compare both" Wi-Fi pauses: each way so far (about once a second).
    pause_ab: Mutex<Option<[crate::pause_ab::Arm; 2]>>,
    /// The least sound to hold (µs), so it isn't ahead of the picture.
    audio_floor: AtomicU64,
    /// The sound buffer (`audio::BUFFER_*`, the viewer's setting).
    audio_buffer: std::sync::atomic::AtomicU8,
    clock_rtt: AtomicU32,
    last_rtt: AtomicU32,
    host_notice: std::sync::atomic::AtomicU8,
    /// Clipboard and files, both ways (M5c).
    clip: Arc<crate::clipboard::ClipLink>,
    queue: FrameQueue,
    input: Mutex<InputTx>,
    cursor: Mutex<CursorState>,
    /// Current stream parameters (`Welcome`, then each `StreamChange`).
    info: Mutex<StreamInfo>,
    info_changes: AtomicU32,
}

/// A viewer connection. Exactly one thread may call `wait_frame`/`release_frame`.
/// Input methods may be called from any thread.
pub struct Client {
    shared: Arc<ClientShared>,
    ctl: TlsWriter,
    host_os: u8,
    host_caps: u8,
    host: SocketAddrV4,
    peer: Peer,
    threads: Vec<JoinHandle<()>>,
}

/// Result of [`Client::wait_frame`].
pub enum Wait<'a> {
    Frame(LiveFrameMeta, &'a [u8]),
    Timeout,
    Disconnected,
}

fn reject_error(reason: u8) -> ConnectError {
    match reason {
        REJECT_VERSION => ConnectError::Version,
        REJECT_NOT_PAIRED => ConnectError::NotPaired,
        REJECT_PAIRING_LOCKED => ConnectError::PairingLocked,
        REJECT_WRONG_PIN => ConnectError::WrongPin,
        REJECT_LOOP => ConnectError::Loop,
        REJECT_BUSY => ConnectError::Busy,
        _ => ConnectError::Refused, // REJECT_DENIED
    }
}

/// TCP connect + TLS handshake (no pinning decision yet).
fn open_channel(
    device: &Device,
    host: &str,
    port: u16,
) -> Result<(Channel, SocketAddrV4), ConnectError> {
    let addr = (host, port)
        .to_socket_addrs()
        .map_err(|_| ConnectError::Resolve)?
        .find_map(|a| match a {
            SocketAddr::V4(v4) => Some(v4),
            SocketAddr::V6(_) => None,
        })
        .ok_or(ConnectError::Resolve)?;
    let tcp = TcpStream::connect_timeout(&SocketAddr::V4(addr), Duration::from_secs(3))
        .map_err(|_| ConnectError::Connect)?;
    tcp.set_nodelay(true).map_err(hs_err)?;
    tcp.set_read_timeout(Some(HANDSHAKE_TIMEOUT))
        .map_err(hs_err)?;
    let cfg = tls::client_config(&device.identity).map_err(|_| ConnectError::Identity)?;
    let conn = tls::client_conn(&cfg).map_err(hs_err)?;
    let ch = tls::handshake(tcp, conn).map_err(hs_err)?;
    Ok((ch, addr))
}

/// A pairing in progress: the host is showing a PIN.
pub struct Pairing {
    ch: Channel,
    reader: ControlReader,
    device: Arc<Device>,
    host_name: String,
}

/// Asks `host` to pair. On success the host is showing a PIN; get it from
/// the user and call [`Pairing::finish`] (dropping the `Pairing` cancels).
pub fn pair_begin(device: &Arc<Device>, host: &str, port: u16) -> Result<Pairing, ConnectError> {
    let (mut ch, _) = open_channel(device, host, port)?;
    send_pair(&ch.writer, PAIR_START, device.name.as_bytes()).map_err(hs_err)?;
    let mut reader = ControlReader::new();
    match reader.read_one(&mut ch.reader).map_err(hs_err)? {
        Incoming::Pair(PAIR_READY, name) => Ok(Pairing {
            ch,
            reader,
            device: device.clone(),
            host_name: clean_name(&String::from_utf8_lossy(&name)),
        }),
        Incoming::Control(Control::Reject { reason }) => Err(reject_error(reason)),
        _ => Err(ConnectError::Handshake),
    }
}

impl Pairing {
    /// The name the host gave (shown to the user next to the PIN prompt).
    pub fn host_name(&self) -> &str {
        &self.host_name
    }

    pub fn host_fingerprint(&self) -> Fingerprint {
        self.ch.peer
    }

    /// Runs the PIN exchange. On success both sides have stored each other.
    pub fn finish(mut self, pin: &str) -> Result<Peer, ConnectError> {
        let ch = &mut self.ch;
        let (pake, ours) = pairing::start(false, pin, &self.device.fingerprint(), &ch.peer);
        send_pair(&ch.writer, PAIR_PAKE, &ours).map_err(hs_err)?;
        ch.reader
            .set_read_timeout(Some(HANDSHAKE_TIMEOUT))
            .map_err(hs_err)?;
        let theirs = match self.reader.read_one(&mut ch.reader).map_err(hs_err)? {
            Incoming::Pair(PAIR_PAKE, m) => m,
            Incoming::Control(Control::Reject { reason }) => return Err(reject_error(reason)),
            _ => return Err(ConnectError::Handshake),
        };
        let mut binding = [0u8; 32];
        ch.writer
            .export(pairing::EXPORT_LABEL, &[], &mut binding)
            .map_err(hs_err)?;
        let c = pake
            .finish(&theirs, &binding)
            .ok_or(ConnectError::Handshake)?;
        send_pair(&ch.writer, PAIR_CONFIRM, &c.mac(false)).map_err(hs_err)?;
        match self.reader.read_one(&mut ch.reader).map_err(hs_err)? {
            Incoming::Pair(PAIR_CONFIRM, m) if c.verify(true, &m) => {}
            Incoming::Control(Control::Reject { reason }) => return Err(reject_error(reason)),
            _ => return Err(ConnectError::Handshake),
        }
        self.device
            .add_peer(ch.peer, &self.host_name, ROLE_HOST | ROLE_VIEWER)
            .map_err(|_| ConnectError::Identity)?;
        // (Drop says Bye.)
        self.device
            .peer_with(&ch.peer, ROLE_HOST)
            .ok_or(ConnectError::Identity)
    }
}

impl Drop for Pairing {
    fn drop(&mut self) {
        let _ = send_control(&self.ch.writer, Control::Bye);
    }
}

impl Client {
    /// Connects to a paired host at `host:port`, completes the handshake and
    /// starts receiving. A host we haven't paired with gives
    /// `ConnectError::NotPaired` before anything about us is sent.
    pub fn connect(device: &Arc<Device>, host: &str, port: u16) -> Result<Self, ConnectError> {
        Self::connect_with(device, host, port, ViewerHello::default())
    }

    /// [`Self::connect`], telling the host about this viewer (`hello`).
    /// A results-only connection (v16) to a paired host: its newest session
    /// logs, as text. No session starts there.
    pub fn fetch_results(
        device: &Arc<Device>,
        host: &str,
        port: u16,
    ) -> Result<String, ConnectError> {
        let (mut ch, _) = open_channel(device, host, port)?;
        if device.peer_with(&ch.peer, ROLE_HOST).is_none() {
            let _ = send_control(&ch.writer, Control::Bye);
            return Err(ConnectError::NotPaired);
        }
        send_control(
            &ch.writer,
            Control::Hello {
                version: PROTOCOL_VERSION,
                display_w: 0,
                display_h: 0,
                refresh_hz: 0,
                scale_pct: 0,
                caps: crate::protocol::CAP_RESULTS_ONLY,
                mode: 0,
                seen_count: 0,
                seen_by: [[0u8; 8]; MAX_SEEN_BY],
            },
        )
        .map_err(hs_err)?;
        ch.reader
            .set_read_timeout(Some(HANDSHAKE_TIMEOUT))
            .map_err(hs_err)?;
        let mut reader = ControlReader::new();
        let mut text = Vec::new();
        loop {
            match reader.read_one(&mut ch.reader).map_err(hs_err)? {
                Incoming::Results(b) if b.is_empty() => break,
                Incoming::Results(b) => text.extend_from_slice(&b),
                Incoming::Control(Control::Reject { reason }) => return Err(reject_error(reason)),
                Incoming::Control(Control::Welcome { .. }) => return Err(ConnectError::Version),
                Incoming::Control(Control::Bye) => break,
                _ => {}
            }
        }
        let _ = send_control(&ch.writer, Control::Bye);
        Ok(String::from_utf8_lossy(&text).into_owned())
    }

    /// Asks a paired host (v23, ADR 0038) to start a test session from
    /// there; its `TEST_*` reply.
    pub fn request_test(
        device: &Arc<Device>,
        host: &str,
        port: u16,
        plan: &crate::testreq::TestPlan,
    ) -> Result<u8, ConnectError> {
        let (mut ch, _) = open_channel(device, host, port)?;
        if device.peer_with(&ch.peer, ROLE_HOST).is_none() {
            let _ = send_control(&ch.writer, Control::Bye);
            return Err(ConnectError::NotPaired);
        }
        send_control(
            &ch.writer,
            Control::Hello {
                version: PROTOCOL_VERSION,
                display_w: 0,
                display_h: 0,
                refresh_hz: 0,
                scale_pct: 0,
                caps: crate::protocol::CAP_TEST,
                mode: 0,
                seen_count: 0,
                seen_by: [[0u8; 8]; MAX_SEEN_BY],
            },
        )
        .map_err(hs_err)?;
        send_control(&ch.writer, plan.to_control()).map_err(hs_err)?;
        ch.reader
            .set_read_timeout(Some(HANDSHAKE_TIMEOUT))
            .map_err(hs_err)?;
        let mut reader = ControlReader::new();
        loop {
            match reader.read_one(&mut ch.reader).map_err(hs_err)? {
                Incoming::Control(Control::TestReply { code }) => {
                    let _ = send_control(&ch.writer, Control::Bye);
                    return Ok(code);
                }
                Incoming::Control(Control::Reject { reason }) => return Err(reject_error(reason)),
                Incoming::Control(Control::Welcome { .. }) => return Err(ConnectError::Version),
                Incoming::Control(Control::Bye) => return Err(ConnectError::Version),
                _ => {}
            }
        }
    }

    pub fn connect_with(
        device: &Arc<Device>,
        host: &str,
        port: u16,
        hello: ViewerHello,
    ) -> Result<Self, ConnectError> {
        let (mut ch, addr) = open_channel(device, host, port)?;
        // Who sees this machine (for the host's no-loop check).
        let seen: Vec<SeenId> = device.seen_by().into_iter().take(MAX_SEEN_BY).collect();
        let Some(peer) = device.peer_with(&ch.peer, ROLE_HOST) else {
            let _ = send_control(&ch.writer, Control::Bye);
            return Err(ConnectError::NotPaired);
        };
        send_control(
            &ch.writer,
            Control::Hello {
                version: PROTOCOL_VERSION,
                display_w: hello.display_w,
                display_h: hello.display_h,
                refresh_hz: hello.refresh_hz,
                scale_pct: hello.scale_pct,
                caps: hello.caps,
                mode: hello.mode,
                seen_count: seen.len() as u8,
                seen_by: {
                    let mut s = [[0u8; 8]; MAX_SEEN_BY];
                    for (d, id) in s.iter_mut().zip(seen.iter()) {
                        *d = *id;
                    }
                    s
                },
            },
        )
        .map_err(hs_err)?;
        ch.reader
            .set_read_timeout(Some(APPROVAL_TIMEOUT))
            .map_err(hs_err)?;
        let mut reader = ControlReader::new();
        let (info, udp_port, session_id, host_os, host_caps) = match reader
            .read_one(&mut ch.reader)
            .map_err(hs_err)?
        {
            Incoming::Control(Control::Welcome {
                version,
                info,
                udp_port,
                session_id,
                host_os,
                host_caps,
            }) if version == PROTOCOL_VERSION => (info, udp_port, session_id, host_os, host_caps),
            Incoming::Control(Control::Welcome { .. }) => return Err(ConnectError::Version),
            Incoming::Control(Control::Reject { reason }) => return Err(reject_error(reason)),
            _ => return Err(hs_err("the host's first reply wasn't Welcome")),
        };
        let (from_host, to_host) = media_secrets(&ch.writer, session_id).map_err(hs_err)?;
        let host_udp = SocketAddrV4::new(*addr.ip(), udp_port);
        let sock = |_| ConnectError::Socket;
        let udp = udp_socket(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)).map_err(sock)?;
        udp.set_read_timeout(Some(Duration::from_millis(100)))
            .map_err(sock)?;
        let mut tx = InputTx {
            sender: InputSender::new(session_id),
            udp: udp.try_clone().map_err(sock)?,
            dest: host_udp,
            sealer: Sealer::new(to_host, session_id),
            punch: encode_punch(session_id),
            session_id,
            nack: [0; crate::protocol::NACK_HEADER + 2 * crate::protocol::NACK_MAX],
            last_send_us: 0,
            marking: crate::qos::mark(&udp, crate::qos::Class::Input, host_udp),
            keepalives: 0,
            plain: [0; MAX_INPUT_DATAGRAM],
            wire: [0; WIRE_MAX],
            packets: 0,
            active: false,
        };
        tx.send_punch();
        ch.reader
            .set_read_timeout(Some(Duration::from_millis(20)))
            .map_err(hs_err)?;

        let shared = Arc::new(ClientShared {
            wake_to: (device.clone(), ch.peer, *addr.ip()),
            stop: AtomicBool::new(false),
            connected: AtomicBool::new(true),
            host_bye: AtomicBool::new(false),
            end_why: Mutex::new(String::new()),
            clip: Arc::new(crate::clipboard::ClipLink::new(Some(frame_writer(
                ch.writer.clone(),
            )))),
            want_keyframe: AtomicBool::new(false),
            rfi: host_caps & crate::protocol::HOST_CAP_RFI != 0,
            lost_good: AtomicU64::new(0),
            rfi_recoveries: AtomicU64::new(0),
            trials: std::array::from_fn(|_| AtomicU32::new(0)),
            keyframe_requests: AtomicU32::new(0),
            queue_full: AtomicU64::new(0),
            rx: AtomicRx::default(),
            crypto_bad: AtomicU64::new(0),
            crypto_replayed: AtomicU64::new(0),
            clock_valid: AtomicBool::new(false),
            clock_offset: AtomicI64::new(0),
            frame_lo: AtomicU32::new(u32::MAX),
            frame_hi: AtomicU32::new(0),
            frame_sum: AtomicU64::new(0),
            frame_n: AtomicU32::new(0),
            spikes: Mutex::new(Default::default()),
            rate_sum: AtomicU64::new(0),
            rate_n: AtomicU32::new(0),
            video_limit: AtomicU32::new(0),
            colour_auto: AtomicBool::new(false),
            auto_full: AtomicBool::new(true),
            colour_switches: AtomicU32::new(0),
            // As the Hello asked, until the app sends a view.
            app_mode: std::sync::atomic::AtomicU8::new(hello.mode),
            app_allow_444: AtomicBool::new(
                hello.caps & crate::protocol::CAP_HEVC_444 != 0
                    && hello.caps & crate::protocol::CAP_PREFER_420 == 0,
            ),
            video_backoffs: AtomicU32::new(0),
            video_lowest: AtomicU32::new(0),
            audio_ring: Mutex::new(None),
            audio_stats: Mutex::new(Default::default()),
            pause_ab: Mutex::new(None),
            audio_floor: AtomicU64::new(0),
            audio_buffer: std::sync::atomic::AtomicU8::new(crate::audio::BUFFER_LOWEST),
            clock_rtt: AtomicU32::new(0),
            last_rtt: AtomicU32::new(0),
            host_notice: std::sync::atomic::AtomicU8::new(0),
            queue: FrameQueue::new(),
            input: Mutex::new(tx),
            cursor: Mutex::new(CursorState::default()),
            info: Mutex::new(info),
            info_changes: AtomicU32::new(0),
        });
        let Channel {
            reader: tls_in,
            writer,
            ..
        } = ch;
        let ctl = writer.clone();
        let threads = vec![
            spawn_receiver(
                shared.clone(),
                udp,
                host_udp,
                Opener::new(from_host, session_id),
            ),
            spawn_control(shared.clone(), tls_in, writer, reader),
            spawn_keepalive(shared.clone()),
        ];
        Ok(Self {
            shared,
            ctl,
            host_os,
            host_caps,
            host: addr,
            peer,
            threads,
        })
    }

    /// Current stream parameters (they change after a `StreamChange`).
    pub fn info(&self) -> StreamInfo {
        *lock(&self.shared.info)
    }

    /// What the host is (`protocol::HOST_OS_*`).
    pub fn host_os(&self) -> u8 {
        self.host_os
    }

    /// Sends text now, or offers a picture (`CLIP_PNG`); a newer copy
    /// replaces what's still waiting. M5c.
    pub fn send_clipboard(&self, item: crate::clipboard::ClipItem) {
        self.shared.clip.send_item(item);
    }

    /// Offers copies of these files and folders (sent if pasted). M5c.
    pub fn send_files(&self, paths: Vec<std::path::PathBuf>) {
        self.shared.clip.send_files(paths);
    }

    /// Text from the other side, once.
    pub fn take_clipboard(&self) -> Option<crate::clipboard::ClipItem> {
        self.shared.clip.take_item()
    }

    /// A new offer (a picture or files) from the other side, once.
    pub fn take_offer(&self) -> Option<crate::clipboard::Offer> {
        self.shared.clip.take_offer()
    }

    /// Pasted: fetches offer `id` (call until it isn't `Pending`).
    pub fn fetch(&self, id: u32) -> crate::clipboard::FetchState {
        self.shared.clip.fetch(id)
    }

    /// The clipboard link itself, for a clipboard thread of the app's own.
    pub fn clip_link(&self) -> Arc<crate::clipboard::ClipLink> {
        self.shared.clip.clone()
    }

    /// Accept files from the other side into `dir` (`None`, the default:
    /// refuse them).
    pub fn set_file_dir(&self, dir: Option<std::path::PathBuf>) {
        self.shared.clip.set_file_dir(dir);
    }

    pub fn clip_progress(&self) -> crate::clipboard::ClipProgress {
        self.shared.clip.progress()
    }

    /// The host ended the session on purpose (said Bye), rather than the
    /// connection dropping.
    pub fn host_said_bye(&self) -> bool {
        self.shared.host_bye.load(Ordering::Relaxed)
    }

    /// Why the connection ended ("" while it lasts).
    pub fn end_reason(&self) -> String {
        lock(&self.shared.end_why).clone()
    }

    /// What the host can do (`protocol::HOST_CAP_*`).
    pub fn host_caps(&self) -> u8 {
        self.host_caps
    }

    /// Losses recovered without a keyframe (v20).
    pub fn rfi_recoveries(&self) -> u64 {
        self.shared.rfi_recoveries.load(Ordering::Relaxed)
    }

    /// Counts `StreamChange`s so far (poll to notice one).
    pub fn info_changes(&self) -> u32 {
        self.shared.info_changes.load(Ordering::Acquire)
    }

    /// Asks the host for view mode `mode` (`MODE_*`); `allow_444` false
    /// asks for 4:2:0. The host answers with a `StreamChange` (or not, if it
    /// can't change; a PC host always shows its own screen).
    pub fn set_mode(&self, mode: u8, allow_444: bool) {
        let sh = &self.shared;
        sh.app_mode.store(mode, Ordering::Relaxed);
        sh.app_allow_444.store(allow_444, Ordering::Relaxed);
        let allow_444 = allow_444
            && (!sh.colour_auto.load(Ordering::Relaxed) || sh.auto_full.load(Ordering::Relaxed));
        let _ = send_control(&self.ctl, Control::SetMode { mode, allow_444 });
    }

    /// Auto colour (a trial): 4:4:4 while the link has room, 4:2:0 while
    /// rate control holds the video well down (`colourauto`). The app
    /// still says whether 4:4:4 may be used at all (`set_mode`).
    pub fn set_colour_auto(&self, on: bool) {
        self.shared.colour_auto.store(on, Ordering::Relaxed);
    }

    /// For the results: auto colour's state, if it's on.
    pub fn colour_auto_line(&self) -> Option<String> {
        let sh = &self.shared;
        sh.colour_auto.load(Ordering::Relaxed).then(|| {
            format!(
                "colour: auto (trial): {} now, switched {} times (4:2:0 below {} Mbps)",
                if sh.auto_full.load(Ordering::Relaxed) {
                    "4:4:4 allowed"
                } else {
                    "4:2:0"
                },
                sh.colour_switches.load(Ordering::Relaxed),
                crate::colourauto::SQUEEZED_BPS / 1_000_000
            )
        })
    }

    /// At most `hz` frames a second from the host (0: no cap).
    pub fn set_frame_cap(&self, hz: u16) {
        let _ = send_control(&self.ctl, Control::FrameCap { hz });
    }

    /// Where the host's sound goes (`SOUND_*`, v21).
    pub fn set_sound_mode(&self, mode: u8) {
        let _ = send_control(&self.ctl, Control::Sound { mode });
    }

    /// This screen's refresh period, and a shift for the host's sending
    /// (`phaselock`).
    pub fn pace(&self, period_ns: u32, shift_us: i32) {
        let _ = send_control(
            &self.ctl,
            Control::Pace {
                period_ns,
                shift_us,
            },
        );
    }

    /// A trial value for the host (`TUNE_*`; scorecard sessions only).
    pub fn send_tune(&self, key: u8, value: u32) {
        if let Some(t) = self.shared.trials.get(key as usize) {
            t.store(value.saturating_add(1), Ordering::Relaxed);
        }
        let _ = send_control(&self.ctl, Control::Tune { key, value });
    }

    pub fn host(&self) -> SocketAddrV4 {
        self.host
    }

    /// A scorecard trial's value for `key` (`TUNE_*`), if one was sent.
    pub fn trial(&self, key: u8) -> Option<u32> {
        match self
            .shared
            .trials
            .get(key as usize)?
            .load(Ordering::Relaxed)
        {
            0 => None,
            v => Some(v - 1),
        }
    }

    /// The paired host we're connected to.
    pub fn peer(&self) -> &Peer {
        &self.peer
    }

    /// Waits up to `timeout` for the next frame. The returned bytes stay valid
    /// until [`Self::release_frame`]; call it before waiting again.
    pub fn wait_frame(&self, timeout: Duration) -> Wait<'_> {
        let sh = &self.shared;
        match sh.queue.front(timeout, &sh.connected) {
            Some(f) => Wait::Frame(f.meta, &f.data),
            None if !sh.connected.load(Ordering::Relaxed) => Wait::Disconnected,
            None => Wait::Timeout,
        }
    }

    pub fn release_frame(&self) {
        self.shared.queue.pop();
    }

    /// Ask the host for an IDR (e.g. after a decode error).
    pub fn request_keyframe(&self) {
        self.shared.want_keyframe.store(true, Ordering::Relaxed);
    }

    // --- input (sent at once; any thread) ---

    fn input(&self, f: impl FnOnce(&mut InputSender, u64)) {
        let now = clock::now_us();
        let mut tx = lock(&self.shared.input);
        f(&mut tx.sender, now);
        tx.flush(now);
    }

    /// Key down (repeat downs for auto-repeat) or up. `hid` from `keymap`.
    pub fn input_key(&self, hid: u8, down: bool) {
        self.input(|s, now| s.key(now, hid, down));
    }

    /// Button down/up at normalised position (0..=65535).
    pub fn input_button(&self, button: u8, down: bool, x: u16, y: u16) {
        self.input(|s, now| s.button(now, button, down, x, y));
    }

    pub fn input_move(&self, x: u16, y: u16) {
        self.input(|s, _| s.move_to(x, y));
    }

    /// Wheel units (120 = one notch); `dy > 0` up, `dx > 0` right.
    pub fn input_scroll(&self, dy: i16, dx: i16) {
        self.input(|s, now| s.scroll(now, dy, dx));
    }

    /// Relative movement (games) on or off; see `input` module docs.
    pub fn input_relative(&self, on: bool) {
        self.input(|s, _| s.set_relative(on));
    }

    /// Movement in relative mode (mouse counts).
    pub fn input_move_by(&self, dx: i32, dy: i32) {
        self.input(|s, _| s.move_by(dx, dy));
    }

    /// Lets go of everything held (focus lost).
    pub fn input_release_all(&self) {
        self.input(|s, now| s.release_all(now));
    }

    /// When input packet `seq` was sent (local µs), for input -> screen.
    pub fn input_sent_at(&self, seq: u32) -> Option<u64> {
        lock(&self.shared.input).sender.sent_at(seq)
    }

    /// The host's pointer. Copies the image into `rgba` (resized) if
    /// `generation` differs from `seen`; returns the info either way.
    pub fn cursor(&self, seen: u32, rgba: &mut Vec<u8>) -> CursorInfo {
        let c = lock(&self.shared.cursor);
        if c.info.generation != seen {
            rgba.clear();
            rgba.extend_from_slice(&c.rgba);
        }
        c.info
    }

    pub fn stats(&self) -> ClientStats {
        let sh = &self.shared;
        let (events, packets, qos, keepalives) = {
            let tx = lock(&sh.input);
            (
                tx.sender.events_total,
                tx.packets,
                tx.marking.state as u32,
                tx.keepalives,
            )
        };
        ClientStats {
            rx: sh.rx.load(),
            queue_full: sh.queue_full.load(Ordering::Relaxed),
            keyframe_requests: sh.keyframe_requests.load(Ordering::Relaxed),
            connected: sh.connected.load(Ordering::Relaxed),
            clock_valid: sh.clock_valid.load(Ordering::Acquire),
            clock_offset_us: sh.clock_offset.load(Ordering::Relaxed),
            clock_rtt_us: sh.clock_rtt.load(Ordering::Relaxed),
            last_rtt_us: sh.last_rtt.load(Ordering::Relaxed),
            input_events: events,
            input_packets: packets,
            host_notice: sh.host_notice.load(Ordering::Relaxed),
            crypto_bad: sh.crypto_bad.load(Ordering::Relaxed),
            crypto_replayed: sh.crypto_replayed.load(Ordering::Relaxed),
            qos,
            keepalives,
            video_limit_bps: sh.video_limit.load(Ordering::Relaxed),
            video_backoffs: sh.video_backoffs.load(Ordering::Relaxed),
            video_lowest_bps: sh.video_lowest.load(Ordering::Relaxed),
        }
    }

    /// The ring of decoded sound the output device reads (M4b), once the
    /// host sends sound.
    pub fn audio_ring(&self) -> Option<Arc<crate::audio::PcmRing>> {
        lock(&self.shared.audio_ring).clone()
    }

    /// Hold at least `us` of sound (20–80 ms), so it plays with a picture
    /// that's slower than it (M4b): the viewer measures both.
    pub fn set_audio_min_target(&self, us: u64) {
        self.shared.audio_floor.store(us, Ordering::Relaxed);
    }

    /// The steadier sound buffer (more delay, fewer gaps; a setting).
    pub fn set_audio_steady(&self, on: bool) {
        self.set_audio_buffer(if on {
            crate::audio::BUFFER_STEADY
        } else {
            crate::audio::BUFFER_LOWEST
        });
    }

    /// The sound buffer: `audio::BUFFER_*` (auto: a trial).
    pub fn set_audio_buffer(&self, mode: u8) {
        self.shared.audio_buffer.store(mode, Ordering::Relaxed);
    }

    /// Wait out Wi-Fi pauses before giving up on a frame (the viewer's
    /// setting; trial `nackwait`, `TUNE_NACK_WAIT`). A trial sent with
    /// `send_tune` sets the same.
    pub fn set_wait_out_pauses(&self, on: bool) {
        self.shared.trials[crate::protocol::TUNE_NACK_WAIT as usize]
            .store(if on { 2 } else { 1 }, Ordering::Relaxed);
    }

    /// Compare both ways of handling Wi-Fi pauses in this session: off and
    /// on every 30 s, each counted apart (`pause_ab`; `trial` then says 2).
    pub fn set_compare_pauses(&self) {
        self.shared.trials[crate::protocol::TUNE_NACK_WAIT as usize].store(3, Ordering::Relaxed);
    }

    /// The comparison's results line, if comparing.
    pub fn pause_ab_line(&self) -> Option<String> {
        lock(&self.shared.pause_ab)
            .as_ref()
            .map(crate::pause_ab::line)
    }

    /// What the sound did so far (M4b).
    pub fn audio_stats(&self) -> crate::audio::AudioStats {
        *lock(&self.shared.audio_stats)
    }

    /// Wi-Fi delay spikes so far, and their likely cause (M4 step 5).
    pub fn spikes(&self) -> crate::spikes::SpikeSummary {
        *lock(&self.shared.spikes)
    }

    /// Maps a host timestamp to the local clock, once clock sync has a sample.
    pub fn host_to_local(&self, host_us: u64) -> Option<u64> {
        let sh = &self.shared;
        sh.clock_valid
            .load(Ordering::Acquire)
            .then(|| clock::host_to_local(host_us, sh.clock_offset.load(Ordering::Relaxed)))
    }
}

/// Datagrams -> open -> reassembler -> queue. Re-punches every second until
/// video flows, then every 5 s.
/// One datagram from the host, opened: to the sound or the picture.
fn deliver(
    r: &mut Reassembler,
    audio: &mut Option<crate::audio::AudioReceiver>,
    sh: &ClientShared,
    plain: &[u8],
    now: u64,
) {
    if crate::audio::is_audio(plain) {
        if audio.is_none() {
            *audio = crate::audio::AudioReceiver::new().ok();
            if let Some(a) = audio.as_ref() {
                *lock(&sh.audio_ring) = Some(a.ring());
            }
        }
        if let Some(a) = audio.as_mut() {
            a.push(plain, now);
        }
    } else {
        r.push(plain, now);
    }
}

fn spawn_receiver(
    sh: Arc<ClientShared>,
    udp: UdpSocket,
    host_udp: SocketAddrV4,
    mut opener: Opener,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let mut r = Reassembler::new();
        r.set_rfi(sh.rfi);
        let mut buf = [0u8; WIRE_MAX + 64];
        let mut last_punch = clock::now_us();
        let mut short_wait = false;
        let mut spikes = crate::spikes::SpikeDetector::default();
        let mut audio: Option<crate::audio::AudioReceiver> = None;
        let mut spikes_published = 0u64;
        let host_ip = std::net::IpAddr::V4(*host_udp.ip());
        let mut ab: Option<crate::pause_ab::PauseAb> = None;
        let mut ab_published = 0u64;
        while !sh.stop.load(Ordering::Relaxed) && sh.connected.load(Ordering::Relaxed) {
            let now = clock::now_us();
            let every = if r.stats.packets == 0 {
                1_000_000
            } else {
                5_000_000
            };
            if now.saturating_sub(last_punch) >= every {
                lock(&sh.input).send_punch();
                last_punch = now;
            }
            // Wake every 2 ms while a frame is incomplete: NACKs and giving
            // up are timed (M4).
            // Sound plays from a buffer that must be kept topped up.
            let short = r.pending() || audio.is_some();
            if short != short_wait {
                let t = if short { 2 } else { 100 };
                let _ = udp.set_read_timeout(Some(Duration::from_millis(t)));
                short_wait = short;
            }
            r.set_rtt(sh.last_rtt.load(Ordering::Relaxed));
            let wait = match sh.trials[crate::protocol::TUNE_NACK_WAIT as usize]
                .load(Ordering::Relaxed)
            {
                3 => {
                    let ab = ab.get_or_insert_with(|| crate::pause_ab::PauseAb::new(now, &r.stats));
                    let w = ab.tick(now, &r.stats);
                    if now.saturating_sub(ab_published) >= 1_000_000 {
                        if let Ok(mut p) = sh.pause_ab.try_lock() {
                            *p = Some(ab.totals(now, &r.stats));
                        }
                        ab_published = now;
                    }
                    w
                }
                v => v == 2,
            };
            r.set_wait_out_pauses(wait);
            match udp.recv_from(&mut buf) {
                Ok((n, from)) if from.ip() == host_ip => match opener.open(&mut buf[..n]) {
                    Ok(plain) if crate::protocol::is_keepalive(plain) => {}
                    Ok(plain) => deliver(&mut r, &mut audio, &sh, plain, clock::now_us()),
                    Err(_) => {
                        sh.crypto_bad.store(opener.stats.bad, Ordering::Relaxed);
                        sh.crypto_replayed
                            .store(opener.stats.replayed, Ordering::Relaxed);
                        continue;
                    }
                },
                Ok(_) => continue,
                Err(_) if !short => continue,
                Err(_) => {}
            }
            let now = clock::now_us();
            if let Some(a) = audio.as_mut() {
                a.set_rtt(sh.last_rtt.load(Ordering::Relaxed));
                a.set_min_target(sh.audio_floor.load(Ordering::Relaxed));
                a.set_buffer(sh.audio_buffer.load(Ordering::Relaxed));
                a.set_clock_offset(
                    sh.clock_valid
                        .load(Ordering::Acquire)
                        .then(|| sh.clock_offset.load(Ordering::Relaxed)),
                );
                a.tick(now, |first, count| {
                    lock(&sh.input).send_audio_nack(first, count)
                });
                if let Ok(mut s) = sh.audio_stats.try_lock() {
                    *s = a.stats;
                }
            }
            r.poll(now, |id, ix| lock(&sh.input).send_nack(id, ix));
            while let Some(f) = r.pop(now) {
                let meta = LiveFrameMeta {
                    frame_id: f.frame_id,
                    flags: f.flags,
                    packets: f.packets,
                    encode_us: f.encode_us,
                    input_seq: f.input_seq,
                    capture_ts_us: f.capture_ts_us,
                    first_packet_us: f.first_packet_us,
                    last_packet_us: f.last_packet_us,
                    queued_us: clock::now_us(),
                };
                // Its network time: sent by the host (capture + encode, host
                // clock) to its last packet here.
                if f.flags & crate::protocol::FLAG_IDR == 0
                    && sh.clock_valid.load(Ordering::Acquire)
                {
                    let off = sh.clock_offset.load(Ordering::Relaxed);
                    let sent = clock::host_to_local(f.capture_ts_us + f.encode_us as u64, off);
                    let d = f.last_packet_us.saturating_sub(sent).min(u32::MAX as u64) as u32;
                    sh.frame_lo.fetch_min(d, Ordering::Relaxed);
                    sh.frame_hi.fetch_max(d, Ordering::Relaxed);
                    sh.frame_sum.fetch_add(d as u64, Ordering::Relaxed);
                    sh.frame_n.fetch_add(1, Ordering::Relaxed);
                    // Spikes: the first packet's time, which a big frame
                    // doesn't stretch.
                    let d1 = f.first_packet_us.saturating_sub(sent).min(u32::MAX as u64) as u32;
                    spikes.feed(f.first_packet_us, d1);
                    sh.rate_sum.fetch_add(d1 as u64, Ordering::Relaxed);
                    sh.rate_n.fetch_add(1, Ordering::Relaxed);
                    if f.first_packet_us.saturating_sub(spikes_published) >= 1_000_000 {
                        if let Ok(mut s) = sh.spikes.try_lock() {
                            *s = spikes.summary();
                            spikes_published = f.first_packet_us;
                        }
                    }
                }
                if !sh.queue.push(meta, f.data) {
                    sh.queue_full.fetch_add(1, Ordering::Relaxed);
                    r.resync();
                }
            }
            // Ask only once something was actually lost or skipped: at start-up
            // the first IDR is usually just still arriving.
            let s = &r.stats;
            let damaged = s.frames_lost + s.frames_skipped + s.bad > 0
                || sh.queue_full.load(Ordering::Relaxed) > 0;
            if r.needs_keyframe() && damaged {
                // Without a keyframe if the host can (v20): tell it the last
                // good frame, and wait a little for its recovery frame.
                if let Some(good) = r.take_rfi_request() {
                    sh.lost_good
                        .store(good.saturating_add(1), Ordering::Relaxed);
                } else {
                    let wait = (sh.last_rtt.load(Ordering::Relaxed) as u64 * 2).max(RFI_WAIT_US);
                    match r.rfi_waiting_since() {
                        Some(t) if now.saturating_sub(t) < wait => {}
                        Some(_) => {
                            r.rfi_give_up();
                            sh.want_keyframe.store(true, Ordering::Relaxed);
                        }
                        None => sh.want_keyframe.store(true, Ordering::Relaxed),
                    }
                }
            }
            sh.rfi_recoveries.store(r.rfi_recoveries, Ordering::Relaxed);
            sh.rx.store(&r.stats);
        }
        sh.queue.wake();
    })
}

/// Keeps this side's radio awake (M4 step 4): a punch whenever nothing was
/// sent to the host for [`crate::protocol::KEEPALIVE_US`], so Wi-Fi power
/// save doesn't add its wake-up delay between frames.
fn spawn_keepalive(sh: Arc<ClientShared>) -> JoinHandle<()> {
    std::thread::spawn(move || {
        while !sh.stop.load(Ordering::Relaxed) && sh.connected.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(4));
            // Never make input wait: busy means it's sending.
            let Ok(mut tx) = sh.input.try_lock() else {
                continue;
            };
            if clock::now_us().saturating_sub(tx.last_send_us) >= crate::protocol::KEEPALIVE_US {
                tx.send_punch();
                tx.keepalives += 1;
            }
        }
    })
}

/// Pings for clock sync, keyframe requests, input heartbeats, pointer
/// updates, disconnect detection.
fn spawn_control(
    sh: Arc<ClientShared>,
    mut tls_in: TlsReader,
    out: TlsWriter,
    mut reader: ControlReader,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let mut sync = ClockSync::default();
        let mut seq = 0u32;
        let mut last_ping = 0u64;
        let mut file_rate = crate::clipboard::RateControl::default();
        let mut video_rate = crate::ratecontrol::VideoRateControl::default();
        let mut colour_auto: Option<crate::colourauto::ColourAuto> = None;
        let mut last_vrate = 0u64;
        let mut vrate_bytes = 0u64;
        let mut last_rate = 0u64;
        let mut last_report = (0u64, 0u64);
        let mut last_kf = 0u64;
        loop {
            if sh.stop.load(Ordering::Relaxed) {
                let _ = send_control(&out, Control::Bye);
                break;
            }
            let now = clock::now_us();
            let interval = if seq < FAST_PINGS {
                50_000
            } else {
                PING_INTERVAL_US
            };
            let mut ok = true;
            if now.saturating_sub(last_ping) >= interval {
                seq += 1;
                last_ping = now;
                let ping = Control::Ping {
                    seq,
                    client_ts: clock::now_us(),
                };
                ok &= send_control(&out, ping).is_ok();
            }
            // Video rate control (M5): back off as soon as a queue builds.
            if now.saturating_sub(last_vrate) >= crate::ratecontrol::TICK_US {
                let dt = now.saturating_sub(last_vrate).max(1) as f64 / 1e6;
                last_vrate = now;
                let st = sh.rx.load();
                let sum = sh.rate_sum.swap(0, Ordering::Relaxed);
                let n = sh.rate_n.swap(0, Ordering::Relaxed);
                let bps = st.bytes.saturating_sub(vrate_bytes) as f64 * 8.0 / dt;
                vrate_bytes = st.bytes;
                let delay = (n > 0).then(|| (sum / n as u64).min(u32::MAX as u64) as u32);
                // A rateticks trial starts from no limit, so the one before
                // doesn't carry over.
                let need = sh.trials[crate::protocol::TUNE_RATE_TICKS as usize]
                    .load(Ordering::Relaxed)
                    .saturating_sub(1);
                if need != video_rate.need_ticks {
                    let mut fresh = crate::ratecontrol::VideoRateControl::default();
                    (fresh.need_ticks, fresh.backoffs, fresh.lowest_bps) =
                        (need, video_rate.backoffs, video_rate.lowest_bps);
                    video_rate = fresh;
                    ok &= send_control(&out, Control::VideoRate { bits_per_s: 0 }).is_ok();
                }
                // Settings read each tick (m5-test144): unset is None.
                let opt = |k: u8| match sh.trials[k as usize].load(Ordering::Relaxed) {
                    0 => None,
                    v => Some(v - 1),
                };
                video_rate.peak_s = opt(crate::protocol::TUNE_RATE_PEAK);
                video_rate.climb_calm_ms = opt(crate::protocol::TUNE_RATE_CLIMB);
                if let Some(limit) = video_rate.tick(now, delay, st.frames_lost + st.late, bps) {
                    ok &= send_control(&out, Control::VideoRate { bits_per_s: limit }).is_ok();
                }
                sh.video_limit.store(video_rate.limit(), Ordering::Relaxed);
                if sh.colour_auto.load(Ordering::Relaxed) {
                    let a =
                        colour_auto.get_or_insert_with(|| crate::colourauto::ColourAuto::new(now));
                    if let Some(full) = a.tick(now, video_rate.limit()) {
                        sh.auto_full.store(full, Ordering::Relaxed);
                        sh.colour_switches.store(a.switches, Ordering::Relaxed);
                        let mode = sh.app_mode.load(Ordering::Relaxed);
                        let allow_444 = full && sh.app_allow_444.load(Ordering::Relaxed);
                        ok &= send_control(&out, Control::SetMode { mode, allow_444 }).is_ok();
                    }
                }
                sh.video_backoffs
                    .store(video_rate.backoffs, Ordering::Relaxed);
                sh.video_lowest
                    .store(video_rate.lowest_bps, Ordering::Relaxed);
            }
            // File speed, both ways, from how the picture is doing.
            if now.saturating_sub(last_rate) >= crate::clipboard::RATE_TICK_US {
                last_rate = now;
                let st = sh.rx.load();
                let lo = sh.frame_lo.swap(u32::MAX, Ordering::Relaxed);
                let hi = sh.frame_hi.swap(0, Ordering::Relaxed);
                let sum = sh.frame_sum.swap(0, Ordering::Relaxed);
                let n = sh.frame_n.swap(0, Ordering::Relaxed);
                // What arrived of the video since the last report (M4 FEC).
                // Saturating: a reordered packet takes one back off the
                // missing count, which can go below the last report's
                // (m4-test1: it wrapped to "100 % loss" and the host
                // doubled the video with parity).
                let expected = st.data_expected.saturating_sub(last_report.0);
                let missing = st.data_missing.saturating_sub(last_report.1).min(expected);
                let rep = Control::ReceiverReport {
                    expected: expected.min(u32::MAX as u64) as u32,
                    missing: missing.min(u32::MAX as u64) as u32,
                };
                last_report = (st.data_expected, st.data_missing);
                ok &= send_control(&out, rep).is_ok();
                file_rate.keep = match sh.trials[crate::protocol::TUNE_FILE_CUT as usize]
                    .load(Ordering::Relaxed)
                {
                    0 => crate::clipboard::FILE_KEEP,
                    c => (c - 1).clamp(10, 95) as f64 / 100.0,
                };
                file_rate.rtt_slack_us = match sh.trials[crate::protocol::TUNE_FILE_RTT as usize]
                    .load(Ordering::Relaxed)
                {
                    0 => crate::clipboard::RTT_SLACK_US,
                    1 => u32::MAX,
                    ms => (ms - 1).saturating_mul(1000),
                };
                // On by default since m5-test151 (QUIETPC: downloads 18.9 ->
                // 27.3 MB/s, typing while copying within target); 0 off.
                let first = sh.trials[crate::protocol::TUNE_FILE_FIRST as usize]
                    .load(Ordering::Relaxed)
                    != 1;
                file_rate.files_first = first && sh.clip.only_incoming();
                // Uploads too since m5-test153 (a 1.7 GB copy to QUIETPC:
                // 5.1 MB/s, halved 765 times, 443 for frames slower).
                file_rate.files_first_up = first && sh.clip.only_outgoing();
                let r = file_rate.tick(
                    now,
                    st.frames_lost + st.late,
                    sh.last_rtt.load(Ordering::Relaxed),
                    (n > 0).then(|| (lo, (sum / n as u64).min(u32::MAX as u64) as u32, hi)),
                    sh.clip.moving(),
                );
                sh.clip.set_rate(r);
                sh.clip.set_halved(file_rate.halved);
                let mut f = Vec::with_capacity(8);
                crate::protocol::encode_file_rate(r as u32, &mut f);
                ok &= out.write_all(&f).is_ok();
            }
            let lost = sh.lost_good.swap(0, Ordering::Relaxed);
            if lost > 0 {
                ok &= send_control(
                    &out,
                    Control::LostFrames {
                        good_capture_us: lost - 1,
                    },
                )
                .is_ok();
            }
            if now.saturating_sub(last_kf) >= KEYFRAME_RETRY_US
                && sh.want_keyframe.swap(false, Ordering::Relaxed)
            {
                last_kf = now;
                sh.keyframe_requests.fetch_add(1, Ordering::Relaxed);
                ok &= send_control(&out, Control::KeyframeRequest).is_ok();
            }
            {
                let mut tx = lock(&sh.input);
                if tx.active && tx.sender.heartbeat_due(now) {
                    tx.flush(now);
                }
            }
            let r = reader.read(&mut tls_in, |m| {
                match m {
                    Message::Clip(_)
                    | Message::FileData(_)
                    | Message::FileCancel(_)
                    | Message::FileRequest(_)
                    | Message::FileRate(_) => {
                        sh.clip.on_message(&m);
                    }
                    Message::Control(Control::Pong {
                        client_ts, host_ts, ..
                    }) => {
                        sync.add(client_ts, host_ts, clock::now_us());
                        if let (Some(off), Some(rtt)) = (sync.offset_us(), sync.best_rtt_us()) {
                            sh.clock_offset.store(off, Ordering::Relaxed);
                            sh.clock_rtt.store(rtt, Ordering::Relaxed);
                            let last = sync.last_rtt_us().unwrap_or(rtt);
                            sh.last_rtt.store(last, Ordering::Relaxed);
                            sh.clock_valid.store(true, Ordering::Release);
                        }
                    }
                    Message::Control(Control::HostNotice { code }) => {
                        sh.host_notice.store(code, Ordering::Relaxed);
                    }
                    Message::Control(Control::HostWake { count, addrs }) => {
                        let (device, fp, ip) = &sh.wake_to;
                        crate::wake::remember(device, fp, *ip, &addrs[..count as usize]);
                    }
                    Message::Control(Control::StreamChange { info }) => {
                        *lock(&sh.info) = info;
                        sh.info_changes.fetch_add(1, Ordering::Release);
                        // The next IDR starts the new stream.
                        sh.want_keyframe.store(true, Ordering::Relaxed);
                    }
                    Message::Control(Control::CursorVisible { visible, captured }) => {
                        let mut c = lock(&sh.cursor);
                        c.info.visible = visible;
                        c.info.captured = captured;
                        c.info.generation = c.info.generation.wrapping_add(1);
                    }
                    Message::Cursor(shape) => {
                        let mut c = lock(&sh.cursor);
                        c.rgba.clear();
                        c.rgba.extend_from_slice(shape.rgba);
                        c.info = CursorInfo {
                            generation: c.info.generation.wrapping_add(1),
                            visible: c.info.visible || c.info.width == 0,
                            width: shape.width,
                            height: shape.height,
                            hot_x: shape.hot_x,
                            hot_y: shape.hot_y,
                            captured: c.info.captured,
                        };
                    }
                    Message::Control(Control::Bye) => {
                        sh.host_bye.store(true, Ordering::Relaxed);
                        return Err(io::ErrorKind::ConnectionAborted.into());
                    }
                    _ => {}
                }
                Ok(())
            });
            if !ok || !matches!(r, Ok(true)) {
                *lock(&sh.end_why) = if ok {
                    end_why(&r)
                } else {
                    "sending to the host failed".into()
                };
                break;
            }
        }
        sh.connected.store(false, Ordering::Relaxed);
        sh.queue.wake();
    })
}

impl Drop for Client {
    fn drop(&mut self) {
        // Let go of anything held before saying goodbye.
        {
            let mut tx = lock(&self.shared.input);
            if tx.active {
                let now = clock::now_us();
                tx.sender.release_all(now);
                tx.flush(now);
            }
        }
        self.shared.stop.store(true, Ordering::Relaxed);
        self.shared.queue.wake();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn local_addresses() {
        for a in [
            "192.168.4.32",
            "10.1.2.3",
            "172.20.0.1",
            "169.254.9.9",
            "127.0.0.1",
            "100.101.102.103",
        ] {
            assert!(is_local(a.parse().unwrap()), "{a}");
        }
        for a in ["8.8.8.8", "100.128.0.1", "172.32.0.1", "203.0.113.5"] {
            assert!(!is_local(a.parse().unwrap()), "{a}");
        }
        assert!(is_local("fe80::1".parse().unwrap()));
        assert!(is_local("fd00::1".parse().unwrap()));
        assert!(is_local("::ffff:192.168.1.2".parse().unwrap()));
        assert!(!is_local("2001:db8::1".parse().unwrap()));
    }

    #[test]
    fn gate_limits_each_address_and_all() {
        let mut g = Gate::new();
        let a: IpAddr = "192.168.1.9".parse().unwrap();
        for _ in 0..GATE_PER_ADDR {
            assert!(g.allow(a, 1_000));
        }
        assert!(!g.allow(a, 1_000));
        // Others still get in, up to the total.
        let mut n = GATE_PER_ADDR;
        for i in 0..255u8 {
            if g.allow(IpAddr::V4(Ipv4Addr::new(10, 0, 0, i)), 2_000) {
                n += 1;
            }
        }
        assert_eq!(n, GATE_TOTAL);
        // After the window, room again.
        assert!(g.allow(a, 1_000 + GATE_WINDOW_US));
    }

    #[test]
    fn a_trickling_stranger_is_cut_off() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let t = std::thread::spawn(move || {
            let mut c = TcpStream::connect(addr).unwrap();
            for _ in 0..60 {
                std::thread::sleep(Duration::from_millis(50));
                if std::io::Write::write_all(&mut c, &[0]).is_err() {
                    break;
                }
            }
        });
        let (mut s, _) = l.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut r = ControlReader::new();
        let t0 = std::time::Instant::now();
        r.until = Some(t0 + Duration::from_millis(300));
        assert!(r.read_one(&mut s).is_err());
        assert!(t0.elapsed() < Duration::from_secs(1));
        drop(s);
        let _ = t.join();
    }
}
