//! Wire formats. `docs/protocol.md` is the source of truth; keep them in sync and
//! bump [`PROTOCOL_VERSION`] on any change.

/// Protocol version. 7 = M3d: `Hello` lists who sees the viewer, so a host
/// can refuse a connection loop (`REJECT_LOOP`). 6 = M3d: `Welcome` says what the host is (OS) and can
/// do (view modes, 4:4:4), so any host/viewer pair works the same way.
/// 5 = M3c: the viewer describes its screen and what it
/// can decode in `Hello`, picks a view mode (`SetMode`), and the host
/// announces new stream parameters mid-session (`StreamChange`).
/// v4 = M6: mutual TLS 1.3, pinned certificates, PIN pairing, AES-GCM sealed
/// datagrams. v3 = M3: input, cursor, `HostNotice`. 21: `Sound` (the
/// viewer's sound on/off).
pub const PROTOCOL_VERSION: u8 = 23;

/// `Sound` modes (v21): the host's sound goes to the viewer (the default;
/// the host's speakers silent), nowhere (the viewer turned it off; the
/// host's speakers stay silent), or to the host's own speakers (off here,
/// played there: the viewer's setting).
pub const SOUND_MODE_VIEWER: u8 = 0;
pub const SOUND_MODE_OFF: u8 = 1;
pub const SOUND_MODE_HOST: u8 = 2;

/// Most "seen by" ids a `Hello` carries (no-loop rule).
pub const MAX_SEEN_BY: usize = 8;

/// `Welcome::host_os`.
pub const HOST_OS_UNKNOWN: u8 = 0;
pub const HOST_OS_WINDOWS: u8 = 1;
pub const HOST_OS_MAC: u8 = 2;

/// `Welcome::host_caps` bits.
/// The host can show the "fit" view modes (a virtual display).
pub const HOST_CAP_VIEW_MODES: u8 = 1;
/// The host can encode 4:4:4 and switch to it mid-session (`SetMode`).
pub const HOST_CAP_444: u8 = 2;
/// The host can show the scorecard's test scene (v17).
pub const HOST_CAP_SCORECARD: u8 = 4;
/// Recovers from a loss without a keyframe (v20): send `LostFrames`, wait
/// for a `FLAG_RECOVERY` frame.
pub const HOST_CAP_RFI: u8 = 8;

/// `Tune` keys (v18): a scorecard session's trial values, so one run can
/// compare several without a new build (SPEC section 0, "Good enough").
/// The still picture's quality frame QP.
pub const TUNE_STILL_QP: u8 = 1;
/// Its wait after the last change (ms).
pub const TUNE_REFINE_AFTER_MS: u8 = 2;
/// Its wait after the last input (ms).
pub const TUNE_REFINE_AFTER_INPUT_MS: u8 = 3;
/// The frame-rate lever: lower when encoding takes this % of the gap.
pub const TUNE_LOAD_PCT: u8 = 4;
/// The scorecard's file part: send a test file of `value` MB through the
/// clipboard's file path (not a setting; the host makes the file and
/// offers it, as if it had been copied).
pub const TUNE_FILE_TEST_MB: u8 = 5;
/// The send-timing lock (v20 `Pace`): 1 on. Off unless a trial turns it on
/// (m5-test55: it made QUIETPC's motion less even; nothing yet shows it
/// helps).
pub const TUNE_PACE: u8 = 6;
/// A still picture's quality passes on a Mac host (default 1; m5-test56:
/// four sharpened 4:4:4 but flooded the Mac's Wi-Fi).
pub const TUNE_REFINE_PASSES: u8 = 7;
/// A Mac host's encoder lets go of the session queue after every frame: 1
/// on (the default since m5-test64), 0 the old loop. While the screen kept
/// changing in 4:4:4 the encoder never let go, so the session loop never
/// read the viewer's switch back to 4:2:0 (2026-11-30). m5-test63's A/B on
/// the Mac: no worse in 4:2:0 or 4:4:4. Hosts that don't know a key ignore
/// it.
pub const TUNE_YIELD: u8 = 8;
/// File copies: the % of their speed kept when the picture's frames come
/// slower or the round trip rises (default 70 since m5-test69; 50 halves,
/// as before). A lost frame or a big spike still halves. The viewer's own
/// setting (it steers file speed); it sends it too, and hosts ignore it.
/// 2026-12-01: a copy to QUIETPC was held to 14 MB/s, halved 119 times for
/// frames 4 ms slower; m5-test68's A/B to QUIETPC: 70 copied 36.3/37.6 MB/s
/// against 28.8/35.6.
pub const TUNE_FILE_CUT: u8 = 9;
/// The Windows viewer's sound output (1: Windows' low-latency shared mode
/// at the device's smallest period, when it has one; 0 the usual 10 ms).
/// The viewer's own setting; hosts ignore it. 2026-12-01 loopback: sound
/// 37 ms behind the picture, 22 of them the output's, 38 ms queued.
pub const TUNE_SOUND_LOW: u8 = 10;
/// A Mac host's sound capture (1: a Core Audio tap, macOS 14.2+, when it
/// starts: the default since m5-test78; 0 ScreenCaptureKit). m5-test76's
/// same-run A/B: sound 59 ms behind the picture against 69, gaps 2 and 2. m5-test71: ScreenCaptureKit
/// handed sound on 36.6 ms after a frame's last sample (worst 58.6), most of
/// Mac -> PC sound's 80 ms behind the picture. Hosts that don't know a key
/// ignore it.
pub const TUNE_SOUND_TAP: u8 = 11;
/// A PC host without the virtual display sends this % of its screen's size
/// (75 or 50: the auto-resolution ladder's steps), shrunk on the GPU, from
/// the start of a scorecard session: to measure what the shrinking costs.
/// Hosts that don't know a key ignore it.
pub const TUNE_SCALE: u8 = 12;
/// A PC host's sound capture thread (1: Windows' "Pro Audio" scheduling
/// class, as music players use, so it keeps running when the PC is busy,
/// the default since m5-test98; 0 a normal thread, to compare). m5-test97,
/// QUIETPC playing YouTube, same run off/on: gaps heard 14 / 6 in ~45 s,
/// sound behind the picture 110 / 29 ms, Windows' late packets 2 / 0.
/// Hosts that don't know a key ignore it.
pub const TUNE_SOUND_PRIO: u8 = 13;
/// The viewer waits out Wi-Fi pauses before giving up on a frame (1; 0 as
/// before, the default): `Reassembler::set_wait_out_pauses`. Viewer-side
/// only (also a Settings switch); hosts ignore it.
pub const TUNE_NACK_WAIT: u8 = 14;
/// A still picture's quality frame comes only after changes worth this
/// many KB of video since the last (default 100: a clock ticking or a
/// pointer blinking doesn't earn one). The photo test's question: JPEGView
/// redraws a photo with finer resizing a moment after showing it, a change
/// that may cost less (2026-12-10: some photos never sharpened on QUIETPC).
/// Since m5-test135 one frame of 10 KB or more also earns one.
pub const TUNE_REFINE_MIN_KB: u8 = 15;
/// A frame after the screen was still this long (ms, default 250) starts a
/// new picture: sent sharp at once.
pub const TUNE_FIRST_SHARP_MS: u8 = 16;
/// The photo test (ADR 0042): a new value asks for the last picture again
/// at once, near-lossless (QP 8), as the reference the pictures before it
/// are scored against. Not a setting.
pub const TUNE_REFERENCE: u8 = 17;
/// The photo test: 1 copies a few of Windows' wallpaper photos into
/// `%PUBLIC%\Glass\photos` (p01.jpg ...); 2 draws 8 detailed 2700x1800
/// JPEGs into `%PUBLIC%\Glass\photos-detail` (once; kept); 3 also writes
/// the browser test's page, `%PUBLIC%\Glass\page\index.html` (text and
/// those photos; m5-test140). For the viewer to open. Not a setting.
pub const TUNE_PHOTOS: u8 = 18;
/// The viewer's rate control (trial, m5-test134): ticks (100 ms each) the
/// first-packet time must stay high before it backs off (default 4 since
/// m5-test135, 2 before). A big
/// photo's own frame queues the ones after it for a moment; on QUIETPC
/// (2026-12-10) that read as congestion, the limit fell to 24-41 Mbps and
/// detailed photos stopped at 41 dB. The viewer's own setting: hosts
/// ignore it.
pub const TUNE_RATE_TICKS: u8 = 19;
/// The viewer's file speed (trial, m5-test136): how far (ms) the round
/// trip may rise over its baseline before file data slows (default 30, 10
/// before m5-test136; 0:
/// the round trip doesn't count). Pings share the session's TLS stream
/// with file data, so a copy's own queue raised it: QUIETPC22 -> QUIETPC
/// went at 4.7 MB/s, 530 of 626 halvings for the round trip. The viewer's
/// own setting: hosts ignore it.
pub const TUNE_FILE_RTT: u8 = 20;
/// A new picture's own frame sharp (m5-test137; KB, 0 = off, default 10
/// since m5-test138): within
/// 200 ms of the first change after a still spell, the first frame this big
/// gets its quality frame right behind it. The first change is often small
/// (an image viewer's title), so the first-sharp rule spent itself on that
/// and the photo came coarse, sharpened ~120 ms later (QUIETPC, m5-test136).
pub const TUNE_SHARP_BIG_KB: u8 = 21;
/// No sharp copies mid-video (trial, m5-test139; ms, 0 = off): once frames
/// have come steadily (8 or more in the last 500 ms), a still picture's
/// quality frame waits for a pause this long instead of 60 ms. A 30 fps
/// video with a late frame pauses 67 ms, and each sharp copy (~2 MB at
/// 2560x1440) held up the frames behind it (QUIETPC, YouTube: encode p99
/// 34 ms, max 205; presents p99 79 ms).
pub const TUNE_VIDEO_WAIT_MS: u8 = 22;
/// The scorecard's test sound (m5-test140): 1 plays a tone on the host's
/// output for the session, so its sound goes the way a video's does
/// (Windows' loopback, the device's clock) rather than the silence clock.
/// Not a setting.
pub const TUNE_TEST_SOUND: u8 = 23;
/// GPU keep-awake (setting, m5-test141): the host gives its encoding GPU
/// 16 MB texture copies every 4 ms, so it stays at working clocks between
/// changes. Since m5-test142 automatic by default (unset or 1): 16 since
/// m5-test143 (64 before) while the session is in use (input, or a frame
/// of 20 KB or more, in the last 30 s), idle after. 0 off; 2 or more: that many copies all the time.
/// QUIETPC's RTX 2060 idled at 300 MHz (P8) and each scroll in Edge
/// started on a sleeping GPU. The Windows host only.
pub const TUNE_GPU_AWAKE: u8 = 24;
/// Rate control (m5-test144, the viewer's; seconds, unset/0 off): backing
/// off from no limit starts from the most that arrived in a tick over this
/// long (`ratecontrol::VideoRateControl::peak_s`).
pub const TUNE_RATE_PEAK: u8 = 25;
/// Rate control (m5-test144, the viewer's; ms, unset: off): an unused
/// limit climbs every tick after this long calm (`climb_calm_ms`).
pub const TUNE_RATE_CLIMB: u8 = 26;
/// Sharp copies (m5-test144, the host's; ms, unset: off): QP 16 whenever
/// the last one would arrive within this at the limit
/// (`ratecontrol::still_qp_timed`).
pub const TUNE_SHARP_SEND_MS: u8 = 27;
/// GPU keep-awake (m5-test144, the host's): the automatic mode's level
/// (default 16), ...
pub const TUNE_AWAKE_LEVEL: u8 = 28;
/// ... seconds without use before it idles (default 30), ...
pub const TUNE_AWAKE_IDLE_S: u8 = 29;
/// ... and the KB of a frame that counts as use (default 20).
pub const TUNE_AWAKE_BIG_KB: u8 = 30;
/// GPU keep-awake (m5-test145, the host's): a frame changing at least this
/// many thousandths of the screen counts as use (default 5; 0: by encoded
/// size instead, `TUNE_AWAKE_BIG_KB`). See `screenchange`.
pub const TUNE_AWAKE_AREA: u8 = 31;
/// Sharp at once (m5-test149, the host's; thousandths of the screen; 0
/// off; default 5 since m5-test150): for "the screen was still, then a new picture", changes
/// smaller than this or inside the taskbar don't count. A tray meter
/// redrawing every second kept the screen from ever being still 250 ms,
/// so a new photo never went sharp at once (QUIETPC, the user's JPEGView:
/// "new pictures sent sharp 0", the blur visible again).
pub const TUNE_STILL_AREA: u8 = 32;
/// Files first (m5-test150, the viewer's; 0 off; on by default since
/// m5-test151): while a
/// copy comes to this side, the picture slowing (frames slower, late or
/// lost, the round trip) doesn't slow it; TCP's own pacing does. The file
/// and the picture share the host's sending queue, so the picture's signals
/// held downloads to 10-17 MB/s against 36-44 up (QUIETPC, m5-test149); the
/// user: while a file copies, picture and sound may suffer.
pub const TUNE_FILE_FIRST: u8 = 33;
/// Encoder test (m5-test161, Mac host; 0 off): once the session ends, the
/// host runs its encoder on the scorecard's still text with each setting
/// it can try and writes the bytes and sharpness to its results
/// (`glass results`). Only a scorecard trial sends it.
pub const TUNE_ENCODE_TEST: u8 = 34;
/// How a Mac host sends a still picture's quality frame (m5-test162):
/// 0 an ordinary frame with the bitrate raised for it (until 161:
/// VideoToolbox doesn't give it the bits, ~250 KB, so a 4:4:4 scorecard
/// stopped at 40.8 dB); 1 a keyframe at 400 Mbps with quality over speed
/// (the encoder test: 3.4 MB, sharp); 2 three ordinary ones in a row;
/// 3 (m5-test163) a second session made at the quality settings encodes it
/// as its keyframe, then becomes the ordinary session; 4 (m5-test165) as 3
/// with the spare at speed over quality (3's stays slow after: 23 ms a
/// frame, not 16); 5 as 4 with Quality 1.0; 6 (m5-test166) as 5 at the
/// session's own rate.
pub const TUNE_MAC_QUALITY: u8 = 35;
/// `TUNE_MAC_QUALITY` 3 only for a picture still this long, ms (m5-test164;
/// default 200): shorter pauses (video's late frames, a pause in a scroll)
/// get the ordinary quality frame, not a 3.4 MB keyframe.
pub const TUNE_MAC_STILL_MS: u8 = 36;
/// 1: the host sends at most the viewer's refresh, not twice it
/// (m5-test171, a trial: a 60 Hz Mac viewer decoded about twice the
/// pictures it showed, costing its battery).
pub const TUNE_SEND_REFRESH: u8 = 37;
/// Keys are below this.
pub const TUNE_KEYS: u8 = 38;

/// Default TCP control port; the host's UDP media socket uses the same number.
pub const DEFAULT_PORT: u16 = 47800;

/// Frame is an IDR / keyframe.
pub const FLAG_IDR: u8 = 1 << 0;
/// Frame is a still-region refinement update.
pub const FLAG_REFINEMENT: u8 = 1 << 1;
/// This packet is a resend, asked for with a [`Nack`] (M4). Not part of the
/// frame's flags.
pub const FLAG_RESENT: u8 = 1 << 2;
/// The frame recovers from a loss without a keyframe (v20, reference
/// invalidation): it refers only to frames before the one the viewer said
/// was its last good one (`LostFrames`).
pub const FLAG_RECOVERY: u8 = 1 << 3;

/// Header at the start of every video packet. Fixed size, big-endian.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VideoPacketHeader {
    pub stream_id: u8,
    pub flags: u8,
    pub frame_id: u32,
    pub packet_index: u16,
    pub packet_count: u16,
    /// FEC (M4): the frame's data packets are in `fec_groups` interleaved
    /// groups (packet i in group i mod groups), each with `fec_parity`
    /// parity packets after the data: `packet_index` from `packet_count` up.
    /// 0 and 0: no FEC.
    pub fec_groups: u8,
    pub fec_parity: u8,
    /// Host capture timestamp, microseconds on the host clock.
    pub capture_ts_us: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderError {
    TooShort,
    BadVersion(u8),
    /// packet_count == 0 or packet_index past the data and parity packets.
    BadIndex,
}

impl VideoPacketHeader {
    pub const SIZE: usize = 24;

    /// Writes the header into the first [`Self::SIZE`] bytes of `buf`.
    pub fn encode(&self, buf: &mut [u8]) -> Result<(), HeaderError> {
        if buf.len() < Self::SIZE {
            return Err(HeaderError::TooShort);
        }
        if !self.index_ok() {
            return Err(HeaderError::BadIndex);
        }
        buf[0] = PROTOCOL_VERSION;
        buf[1] = self.stream_id;
        buf[2] = self.flags;
        buf[3] = 0; // reserved
        buf[4..8].copy_from_slice(&self.frame_id.to_be_bytes());
        buf[8..10].copy_from_slice(&self.packet_index.to_be_bytes());
        buf[10..12].copy_from_slice(&self.packet_count.to_be_bytes());
        buf[12] = self.fec_groups;
        buf[13] = self.fec_parity;
        buf[14..16].copy_from_slice(&[0, 0]); // reserved
        buf[16..24].copy_from_slice(&self.capture_ts_us.to_be_bytes());
        Ok(())
    }

    /// Parses a header from the first [`Self::SIZE`] bytes of `buf`.
    pub fn decode(buf: &[u8]) -> Result<Self, HeaderError> {
        if buf.len() < Self::SIZE {
            return Err(HeaderError::TooShort);
        }
        if buf[0] != PROTOCOL_VERSION {
            return Err(HeaderError::BadVersion(buf[0]));
        }
        let u16_at = |i: usize| u16::from_be_bytes([buf[i], buf[i + 1]]);
        let u32_at = |i: usize| u32::from_be_bytes(buf[i..i + 4].try_into().unwrap());
        let h = Self {
            stream_id: buf[1],
            flags: buf[2],
            frame_id: u32_at(4),
            packet_index: u16_at(8),
            packet_count: u16_at(10),
            fec_groups: buf[12],
            fec_parity: buf[13],
            capture_ts_us: u64::from_be_bytes(buf[16..24].try_into().unwrap()),
        };
        if !h.index_ok() {
            return Err(HeaderError::BadIndex);
        }
        Ok(h)
    }

    /// Data and parity packets in this packet's frame.
    pub fn total_packets(&self) -> usize {
        self.packet_count as usize + self.fec_groups as usize * self.fec_parity as usize
    }

    /// A parity packet (FEC), not data.
    pub fn is_parity(&self) -> bool {
        self.packet_index >= self.packet_count
    }

    fn index_ok(&self) -> bool {
        self.packet_count > 0 && (self.packet_index as usize) < self.total_packets()
    }
}

/// Per-frame info at the start of each frame's payload (before the Annex-B
/// bytes), so it travels in packet 0. Fixed size, big-endian.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FrameInfo {
    /// Host time from capture to encoded packet out, µs.
    pub encode_us: u32,
    /// Length of the Annex-B data that follows.
    pub frame_len: u32,
    /// Last input packet the host had applied when this frame was captured
    /// (0 = none). The viewer turns it into input -> screen latency.
    pub input_seq: u32,
}

impl FrameInfo {
    pub const SIZE: usize = 12;

    pub fn to_bytes(self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[0..4].copy_from_slice(&self.encode_us.to_be_bytes());
        b[4..8].copy_from_slice(&self.frame_len.to_be_bytes());
        b[8..12].copy_from_slice(&self.input_seq.to_be_bytes());
        b
    }

    pub fn from_bytes(b: &[u8]) -> Option<Self> {
        let at = |i: usize| -> Option<u32> {
            Some(u32::from_be_bytes(b.get(i..i + 4)?.try_into().ok()?))
        };
        Some(Self {
            encode_us: at(0)?,
            frame_len: at(4)?,
            input_seq: at(8)?,
        })
    }
}

/// UDP datagram client -> host that tells the host where to send video (and
/// opens the client's firewall/NAT for the reply). `"GLPN"` + session id.
pub const PUNCH_MAGIC: [u8; 4] = *b"GLPN";
pub const PUNCH_SIZE: usize = 8;

pub fn encode_punch(session_id: u32) -> [u8; PUNCH_SIZE] {
    let mut b = [0u8; PUNCH_SIZE];
    b[0..4].copy_from_slice(&PUNCH_MAGIC);
    b[4..8].copy_from_slice(&session_id.to_be_bytes());
    b
}

pub fn decode_punch(b: &[u8]) -> Option<u32> {
    if b.len() != PUNCH_SIZE || b[0..4] != PUNCH_MAGIC {
        return None;
    }
    Some(u32::from_be_bytes(b[4..8].try_into().ok()?))
}

/// UDP datagram viewer -> host asking for a frame's missing data packets
/// again (M4 NACK): `"GLNK"`, session id u32, frame id u32, count u8, then
/// `count` packet indices (u16). No indices: every data packet of the frame
/// (none of it came). Sealed with the viewer's key, like input.
pub const NACK_MAGIC: [u8; 4] = *b"GLNK";
/// At most this many packet indices in one NACK.
pub const NACK_MAX: usize = 128;
pub const NACK_HEADER: usize = 13;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Nack<'a> {
    pub session_id: u32,
    pub frame_id: u32,
    /// Big-endian u16 packet indices (`count * 2` bytes).
    indices: &'a [u8],
}

impl Nack<'_> {
    /// Writes a NACK into `out` (at least `NACK_HEADER + 2 * NACK_MAX`
    /// bytes); returns its length. Indices past [`NACK_MAX`] are left out.
    pub fn encode(session_id: u32, frame_id: u32, indices: &[u16], out: &mut [u8]) -> usize {
        let n = indices.len().min(NACK_MAX);
        out[0..4].copy_from_slice(&NACK_MAGIC);
        out[4..8].copy_from_slice(&session_id.to_be_bytes());
        out[8..12].copy_from_slice(&frame_id.to_be_bytes());
        out[12] = n as u8;
        for (i, ix) in indices[..n].iter().enumerate() {
            out[NACK_HEADER + 2 * i..NACK_HEADER + 2 * i + 2].copy_from_slice(&ix.to_be_bytes());
        }
        NACK_HEADER + 2 * n
    }

    pub fn decode(b: &[u8]) -> Option<Nack<'_>> {
        if b.len() < NACK_HEADER || b[0..4] != NACK_MAGIC {
            return None;
        }
        let n = b[12] as usize;
        if n > NACK_MAX || b.len() != NACK_HEADER + 2 * n {
            return None;
        }
        Some(Nack {
            session_id: u32::from_be_bytes(b[4..8].try_into().ok()?),
            frame_id: u32::from_be_bytes(b[8..12].try_into().ok()?),
            indices: &b[NACK_HEADER..],
        })
    }

    /// The packet indices asked for (empty: the whole frame).
    pub fn indices(&self) -> impl Iterator<Item = u16> + '_ {
        self.indices
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_be_bytes(*c))
    }

    pub fn whole_frame(&self) -> bool {
        self.indices.is_empty()
    }
}

/// UDP datagram host -> viewer that keeps the viewer's radio awake while
/// no video is going (a still screen): `"GLKA"` + session id, every
/// [`KEEPALIVE_US`] the host sent nothing else (M4 step 4). The viewer's
/// punches do the same the other way.
pub const KEEPALIVE_MAGIC: [u8; 4] = *b"GLKA";
pub const KEEPALIVE_US: u64 = 10_000;

pub fn encode_keepalive(session_id: u32) -> [u8; 8] {
    let mut b = [0u8; 8];
    b[0..4].copy_from_slice(&KEEPALIVE_MAGIC);
    b[4..8].copy_from_slice(&session_id.to_be_bytes());
    b
}

pub fn is_keepalive(b: &[u8]) -> bool {
    b.len() == 8 && b[0..4] == KEEPALIVE_MAGIC
}

/// Stream description sent by the host in [`Control::Welcome`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(C)]
pub struct StreamInfo {
    /// `recording::CODEC_HEVC`.
    pub codec: u8,
    /// `recording::CHROMA_420` or `CHROMA_444`.
    pub chroma: u8,
    pub width: u16,
    pub height: u16,
    /// Host display refresh rate (capture rate cap).
    pub fps: u16,
    /// `MODE_*` the host is streaming.
    pub mode: u8,
}

/// View modes (viewer's choice; the host may fall back to `MODE_HOST_SCREEN`).
/// The host's own screen, scaled on the viewer to fit.
pub const MODE_HOST_SCREEN: u8 = 0;
/// A host display at the viewer's pixel size; things look about as big as on
/// the host's own screen (Mac: HiDPI "looks like" viewer size / 1.5).
pub const MODE_FIT: u8 = 1;
/// A host display at the viewer's pixel size at 1x: most space, smaller text.
pub const MODE_FIT_MORE_SPACE: u8 = 2;
/// A host display at the viewer's pixel size at 2x: larger text.
pub const MODE_FIT_LARGER: u8 = 3;
pub const MODE_COUNT: u8 = 4;

/// `Hello::caps` bits.
/// The viewer can decode HEVC 4:4:4 (8-bit).
pub const CAP_HEVC_444: u8 = 1;
/// The viewer wants 4:2:0 to start with (faster; it may still switch to
/// 4:4:4 later with `SetMode`).
pub const CAP_PREFER_420: u8 = 2;
/// Not a session: send your session results (`Results` frames, then an
/// empty one) and close (v16).
pub const CAP_RESULTS_ONLY: u8 = 4;
/// A scorecard session (v17, ADR 0033): stream the test scene
/// (`scorecard`) at the viewer's size and refresh, not the screen.
pub const CAP_SCORECARD: u8 = 8;
/// Auto resolution (v20, `resladder`): the host may send a smaller size in
/// the same shape when the link can't carry the full one.
pub const CAP_AUTO_RES: u8 = 16;
/// Not a session (v23, ADR 0038): a `TestRequest` follows; the host answers
/// `TestReply` and closes.
pub const CAP_TEST: u8 = 32;
/// A trial on the real screen (ADR 0042, the photo test): the host
/// streams its screen as usual and honours `Tune` values, as in a
/// scorecard session. Hosts that don't know it ignore it.
pub const CAP_TRIALS: u8 = 64;

/// `TestRequest::flags` bits.
/// A scorecard session (ends by itself after about 35 s).
pub const TEST_SCORECARD: u8 = 1;
/// Start in 4:4:4.
pub const TEST_444: u8 = 2;
/// Sound buffer: Steadiest.
pub const TEST_SOUND_STEADY: u8 = 4;
/// The Mac viewer's present mode, bits 3-4 (m5-test165, a trial; other
/// viewers ignore it): 0 as before (presented a few ms before the refresh
/// it's for, shown a refresh later); 1 without waiting for the display's
/// sync (may tear); 2 as 1, presented as soon as it's decoded (from
/// m5-test167 at most one new picture a refresh); 3 (m5-test168) as 2 but
/// in step with the display's sync (no tearing).
pub const TEST_PRESENT_SHIFT: u8 = 3;
pub const TEST_PRESENT_MASK: u8 = 0x18;
/// The viewer asks its host to send at its refresh (`TUNE_SEND_REFRESH`,
/// m5-test171).
pub const TEST_SEND_REFRESH: u8 = 0x20;

/// `TestReply::code`.
/// Started.
pub const TEST_STARTED: u8 = 0;
/// "Allow test sessions started from paired devices" is off there.
pub const TEST_NOT_ALLOWED: u8 = 1;
/// A test session is already running there.
pub const TEST_BUSY: u8 = 2;
/// It couldn't start a viewer (nobody signed in, or it failed).
pub const TEST_FAILED: u8 = 3;

/// `HostNotice` codes: why the host can't do what the viewer expects.
pub const NOTICE_NONE: u8 = 0;
/// An administrator window is in front; Windows drops injected input (UIPI).
pub const NOTICE_INPUT_BLOCKED_ELEVATED: u8 = 1;
/// UAC prompt / lock screen: the secure desktop takes no input and isn't captured.
pub const NOTICE_INPUT_BLOCKED_SECURE_DESKTOP: u8 = 2;
/// Ctrl+Alt+Del was sent, but Windows on the host doesn't let services ask
/// for it (the `SoftwareSASGeneration` policy). Shown for a few seconds.
/// A v22 addition: older viewers show it as 2.
pub const NOTICE_SAS_NEEDS_POLICY: u8 = 3;

/// Why a host refused a viewer.
pub const REJECT_VERSION: u8 = 1;
pub const REJECT_BUSY: u8 = 2;
/// The host doesn't know this viewer (never paired, or forgotten).
pub const REJECT_NOT_PAIRED: u8 = 3;
/// The host's user said no ("ask before each connection").
pub const REJECT_DENIED: u8 = 4;
/// Too many wrong PINs: pairing is off until the host restarts.
pub const REJECT_PAIRING_LOCKED: u8 = 5;
/// Wrong (or expired) PIN.
pub const REJECT_WRONG_PIN: u8 = 6;
/// The host is this machine, or already sees it: the connection would loop.
pub const REJECT_LOOP: u8 = 7;

/// Pairing messages (TLS control channel, before Hello; see `pairing.rs`).
/// Viewer -> host: `name` (UTF-8, ≤ 63 bytes).
pub const PAIR_START: u8 = 11;
/// Host -> viewer: `name`; the host is now showing a PIN.
pub const PAIR_READY: u8 = 12;
/// Either way: SPAKE2 message (33 bytes).
pub const PAIR_PAKE: u8 = 13;
/// Either way: key-confirmation HMAC-SHA256 (32 bytes).
pub const PAIR_CONFIRM: u8 = 14;

fn pair_body_ok(kind: u8, len: usize) -> bool {
    match kind {
        PAIR_START | PAIR_READY => len <= crate::identity::NAME_MAX,
        PAIR_PAKE => len == 33,
        PAIR_CONFIRM => len == 32,
        _ => false,
    }
}

/// Appends a pairing message frame to `out`. False if the body is invalid.
pub fn encode_pair(kind: u8, body: &[u8], out: &mut Vec<u8>) -> bool {
    if !pair_body_ok(kind, body.len()) {
        return false;
    }
    out.extend_from_slice(&((body.len() + 1) as u16).to_be_bytes());
    out.push(kind);
    out.extend_from_slice(body);
    true
}

/// Control-channel messages (TCP). Framing: `u16 length` (big-endian, covers
/// type + body) then `u8 type` then the body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    /// Client -> host, first message: the viewer's screen (pixels, Hz; 0 =
    /// unknown), what it can decode (`CAP_*`) and the view mode it wants.
    Hello {
        version: u8,
        display_w: u16,
        display_h: u16,
        refresh_hz: u16,
        /// The viewer's display scaling, percent (200 on a Retina Mac; 0 =
        /// unknown): a Windows host's virtual display uses the size it
        /// looks like (v15).
        scale_pct: u16,
        caps: u8,
        mode: u8,
        /// Machines that see the viewer (first 8 bytes of their
        /// fingerprints), `seen_count` of them.
        seen_count: u8,
        seen_by: [[u8; 8]; MAX_SEEN_BY],
    },
    /// Host -> client reply to Hello.
    Welcome {
        version: u8,
        info: StreamInfo,
        udp_port: u16,
        session_id: u32,
        /// `HOST_OS_*`.
        host_os: u8,
        /// `HOST_CAP_*` bits.
        host_caps: u8,
    },
    Reject {
        reason: u8,
    },
    /// Client -> host; `client_ts` echoed back for RTT/offset.
    Ping {
        seq: u32,
        client_ts: u64,
    },
    /// Host -> client; `host_ts` taken when the Ping was read.
    Pong {
        seq: u32,
        client_ts: u64,
        host_ts: u64,
    },
    /// Client -> host: the decoder needs an IDR (loss or decode error).
    KeyframeRequest,
    /// Either side, before closing.
    Bye,
    /// Host -> client: the host's pointer is shown or hidden; `captured`:
    /// hidden and held by an app (a game turning its view by mouse movement:
    /// the viewer can switch to relative movement, v22).
    CursorVisible {
        visible: bool,
        captured: bool,
    },
    /// Host -> client: a condition the user should know about (`NOTICE_*`);
    /// `NOTICE_NONE` clears it.
    HostNotice {
        code: u8,
    },
    /// Client -> host: switch to view mode `mode` (`MODE_*`); `allow_444`
    /// false asks for 4:2:0 (e.g. after 4:4:4 failed to decode).
    SetMode {
        mode: u8,
        allow_444: bool,
    },
    /// Host -> client: from the next IDR on, frames have these parameters.
    StreamChange {
        info: StreamInfo,
    },
    /// Client -> host, every 0.25 s (M4): data packets the viewer expected
    /// since the last report and how many of them didn't arrive (rebuilt by
    /// FEC or not). The host sizes its FEC from it.
    ReceiverReport {
        expected: u32,
        missing: u32,
    },
    /// Client -> host (M5 rate control): keep video at or below this many
    /// bits/s (0 = no limit: the host's own setting). Sent when it changes,
    /// and again every second.
    VideoRate {
        bits_per_s: u32,
    },
    /// Client -> host (v18), scorecard sessions only (a host ignores it in
    /// any other): use `value` for `TUNE_*` `key` instead of its own.
    Tune {
        key: u8,
        value: u32,
    },
    /// Client -> host (v19): send at most `hz` frames a second (0: no cap,
    /// the host's own choice). The viewer's Rate menu: its screen's
    /// refresh, half or a third.
    FrameCap {
        hz: u16,
    },
    /// Client -> host (v20): the viewer's exact refresh period, and how far
    /// to move the host's sending (µs; negative: earlier) so frames come
    /// ready a safe margin before its screen refreshes (`phaselock`).
    Pace {
        period_ns: u32,
        shift_us: i32,
    },
    /// Host -> client (v20), after `Welcome`: its network adapters'
    /// hardware addresses, for Wake-on-LAN (`wake`). `count` of them used.
    HostWake {
        count: u8,
        addrs: [crate::wake::WakeAddr; crate::wake::WAKE_MAX],
    },
    /// Client -> host (v20, `HOST_CAP_RFI`): every frame captured after
    /// `good_capture_us` (the last one this viewer decoded) is lost to it.
    /// The host stops referring to them and marks its next frame
    /// `FLAG_RECOVERY`, or sends a keyframe if it can't.
    LostFrames {
        good_capture_us: u64,
    },
    /// Client -> host (v21): where the host's sound goes (`SOUND_*`). Sent
    /// after Welcome when it isn't `SOUND_MODE_VIEWER`, and on each change.
    Sound {
        mode: u8,
    },
    /// Requester -> host (v23, `CAP_TEST` connections only, ADR 0038):
    /// start a viewer session from there to `addr`:`port` (IPv6 or
    /// IPv4-mapped), a host it's paired with, with these settings.
    /// `seconds` 0: until it ends by itself (a scorecard). `pauses`: 0 give
    /// up quickly, 1 wait them out, 2 compare both. `view`: `MODE_*`, or
    /// 255 for the viewer's own choice. `id` names the session in its
    /// results ("test ID").
    TestRequest {
        id: u32,
        addr: [u8; 16],
        port: u16,
        seconds: u16,
        flags: u8,
        pauses: u8,
        view: u8,
    },
    /// Host -> requester: `TEST_*`.
    TestReply {
        code: u8,
    },
}

/// Largest encoded control message (including the 2-byte length).
pub const CONTROL_MAX: usize = 96;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlError {
    /// Need more bytes.
    Incomplete,
    /// Unknown type or wrong body length.
    Malformed,
}

impl Control {
    fn kind(&self) -> u8 {
        match self {
            Control::Hello { .. } => 1,
            Control::Welcome { .. } => 2,
            Control::Reject { .. } => 3,
            Control::Ping { .. } => 4,
            Control::Pong { .. } => 5,
            Control::KeyframeRequest => 6,
            Control::Bye => 7,
            Control::CursorVisible { .. } => 9,
            Control::HostNotice { .. } => 10,
            Control::SetMode { .. } => 15,
            Control::StreamChange { .. } => 16,
            Control::ReceiverReport { .. } => 22,
            Control::VideoRate { .. } => 23,
            Control::Tune { .. } => 25,
            Control::FrameCap { .. } => 26,
            Control::Pace { .. } => 27,
            Control::HostWake { .. } => 28,
            Control::LostFrames { .. } => 29,
            Control::Sound { .. } => 30,
            Control::TestRequest { .. } => 31,
            Control::TestReply { .. } => 32,
        }
    }

    /// Encodes into `buf` and returns the encoded length (≤ [`CONTROL_MAX`]).
    pub fn encode(&self, buf: &mut [u8; CONTROL_MAX]) -> usize {
        let mut n = 3;
        let mut put = |bytes: &[u8]| {
            buf[n..n + bytes.len()].copy_from_slice(bytes);
            n += bytes.len();
        };
        match *self {
            Control::Hello {
                version,
                display_w,
                display_h,
                refresh_hz,
                scale_pct,
                caps,
                mode,
                seen_count,
                seen_by,
            } => {
                put(&[version]);
                put(&display_w.to_be_bytes());
                put(&display_h.to_be_bytes());
                put(&refresh_hz.to_be_bytes());
                put(&scale_pct.to_be_bytes());
                let n = (seen_count as usize).min(MAX_SEEN_BY);
                put(&[caps, mode, n as u8]);
                for id in &seen_by[..n] {
                    put(id);
                }
            }
            Control::SetMode { mode, allow_444 } => put(&[mode, allow_444 as u8]),
            Control::ReceiverReport { expected, missing } => {
                put(&expected.to_be_bytes());
                put(&missing.to_be_bytes());
            }
            Control::VideoRate { bits_per_s } => put(&bits_per_s.to_be_bytes()),
            Control::Tune { key, value } => {
                put(&[key]);
                put(&value.to_be_bytes());
            }
            Control::FrameCap { hz } => put(&hz.to_be_bytes()),
            Control::Pace {
                period_ns,
                shift_us,
            } => {
                put(&period_ns.to_be_bytes());
                put(&shift_us.to_be_bytes());
            }
            Control::LostFrames { good_capture_us } => put(&good_capture_us.to_be_bytes()),
            Control::Sound { mode } => put(&[mode]),
            Control::TestRequest {
                id,
                addr,
                port,
                seconds,
                flags,
                pauses,
                view,
            } => {
                put(&id.to_be_bytes());
                put(&addr);
                put(&port.to_be_bytes());
                put(&seconds.to_be_bytes());
                put(&[flags, pauses, view]);
            }
            Control::TestReply { code } => put(&[code]),
            Control::HostWake { count, addrs } => {
                put(&[count]);
                for a in addrs {
                    put(&a.mac);
                    put(&[a.kind]);
                }
            }
            Control::StreamChange { info } => {
                put(&[info.codec, info.chroma, info.mode, 0]);
                put(&info.width.to_be_bytes());
                put(&info.height.to_be_bytes());
                put(&info.fps.to_be_bytes());
            }
            Control::Welcome {
                version,
                info,
                udp_port,
                session_id,
                host_os,
                host_caps,
            } => {
                put(&[version, info.codec, info.chroma, info.mode]);
                put(&info.width.to_be_bytes());
                put(&info.height.to_be_bytes());
                put(&info.fps.to_be_bytes());
                put(&udp_port.to_be_bytes());
                put(&session_id.to_be_bytes());
                put(&[host_os, host_caps]);
            }
            Control::Reject { reason } => put(&[reason]),
            Control::CursorVisible { visible, captured } => {
                put(&[visible as u8 | (captured as u8) << 1])
            }
            Control::HostNotice { code } => put(&[code]),
            Control::Ping { seq, client_ts } => {
                put(&seq.to_be_bytes());
                put(&client_ts.to_be_bytes());
            }
            Control::Pong {
                seq,
                client_ts,
                host_ts,
            } => {
                put(&seq.to_be_bytes());
                put(&client_ts.to_be_bytes());
                put(&host_ts.to_be_bytes());
            }
            Control::KeyframeRequest | Control::Bye => {}
        }
        buf[2] = self.kind();
        buf[0..2].copy_from_slice(&((n - 2) as u16).to_be_bytes());
        n
    }

    /// Decodes one small message from the start of `buf`; returns it and the
    /// bytes used. Cursor images need [`Message::decode`].
    pub fn decode(buf: &[u8]) -> Result<(Self, usize), ControlError> {
        let (kind, b, used) = decode_frame(buf)?;
        Self::decode_body(kind, b).map(|m| (m, used))
    }

    fn decode_body(kind: u8, b: &[u8]) -> Result<Self, ControlError> {
        let u16_at = |i: usize| u16::from_be_bytes([b[i], b[i + 1]]);
        let u32_at = |i: usize| u32::from_be_bytes(b[i..i + 4].try_into().unwrap());
        let u64_at = |i: usize| u64::from_be_bytes(b[i..i + 8].try_into().unwrap());
        // Hello: 12 bytes, then 8 per "seen by" id.
        if kind == 1 {
            let n = *b.get(11).ok_or(ControlError::Malformed)? as usize;
            if n > MAX_SEEN_BY || b.len() != 12 + 8 * n {
                return Err(ControlError::Malformed);
            }
            let mut seen_by = [[0u8; 8]; MAX_SEEN_BY];
            for (i, id) in seen_by.iter_mut().enumerate().take(n) {
                id.copy_from_slice(&b[12 + 8 * i..20 + 8 * i]);
            }
            return Ok(Control::Hello {
                version: b[0],
                display_w: u16_at(1),
                display_h: u16_at(3),
                refresh_hz: u16_at(5),
                scale_pct: u16_at(7),
                caps: b[9],
                mode: b[10],
                seen_count: n as u8,
                seen_by,
            });
        }
        let want = match kind {
            2 => 18,
            3 => 1,
            4 => 12,
            5 => 20,
            6 | 7 => 0,
            9 | 10 => 1,
            15 => 2,
            16 => 10,
            22 => 8,
            23 => 4,
            25 => 5,
            26 => 2,
            27 => 8,
            28 => 1 + 7 * crate::wake::WAKE_MAX,
            29 => 8,
            30 => 1,
            31 => 27,
            32 => 1,
            _ => return Err(ControlError::Malformed),
        };
        if b.len() != want {
            return Err(ControlError::Malformed);
        }
        let msg = match kind {
            2 => Control::Welcome {
                version: b[0],
                info: StreamInfo {
                    codec: b[1],
                    chroma: b[2],
                    mode: b[3],
                    width: u16_at(4),
                    height: u16_at(6),
                    fps: u16_at(8),
                },
                udp_port: u16_at(10),
                session_id: u32_at(12),
                host_os: b[16],
                host_caps: b[17],
            },
            3 => Control::Reject { reason: b[0] },
            4 => Control::Ping {
                seq: u32_at(0),
                client_ts: u64_at(4),
            },
            5 => Control::Pong {
                seq: u32_at(0),
                client_ts: u64_at(4),
                host_ts: u64_at(12),
            },
            6 => Control::KeyframeRequest,
            9 => Control::CursorVisible {
                visible: b[0] & 1 != 0,
                captured: b[0] & 2 != 0,
            },
            10 => Control::HostNotice { code: b[0] },
            15 => Control::SetMode {
                mode: b[0],
                allow_444: b[1] != 0,
            },
            16 => Control::StreamChange {
                info: StreamInfo {
                    codec: b[0],
                    chroma: b[1],
                    mode: b[2],
                    width: u16_at(4),
                    height: u16_at(6),
                    fps: u16_at(8),
                },
            },
            22 => Control::ReceiverReport {
                expected: u32_at(0),
                missing: u32_at(4),
            },
            23 => Control::VideoRate {
                bits_per_s: u32_at(0),
            },
            25 => Control::Tune {
                key: b[0],
                value: u32_at(1),
            },
            26 => Control::FrameCap { hz: u16_at(0) },
            27 => Control::Pace {
                period_ns: u32_at(0),
                shift_us: u32_at(4) as i32,
            },
            29 => Control::LostFrames {
                good_capture_us: u64_at(0),
            },
            30 => Control::Sound { mode: b[0] },
            31 => Control::TestRequest {
                id: u32::from_be_bytes([b[0], b[1], b[2], b[3]]),
                addr: b[4..20].try_into().expect("16 bytes"),
                port: u16_at(20),
                seconds: u16_at(22),
                flags: b[24],
                pauses: b[25],
                view: b[26],
            },
            32 => Control::TestReply { code: b[0] },
            28 => Control::HostWake {
                count: b[0].min(crate::wake::WAKE_MAX as u8),
                addrs: std::array::from_fn(|i| {
                    let at = 1 + i * 7;
                    crate::wake::WakeAddr {
                        mac: b[at..at + 6].try_into().unwrap(),
                        kind: b[at + 6],
                    }
                }),
            },
            _ => Control::Bye,
        };
        Ok(msg)
    }
}

/// Largest control frame of any type (2-byte length + up to 65535).
pub const FRAME_MAX: usize = 2 + u16::MAX as usize;

/// Splits one frame off the front of `buf`: (type, body, bytes used).
pub fn decode_frame(buf: &[u8]) -> Result<(u8, &[u8], usize), ControlError> {
    if buf.len() < 2 {
        return Err(ControlError::Incomplete);
    }
    let len = u16::from_be_bytes([buf[0], buf[1]]) as usize;
    if len == 0 {
        return Err(ControlError::Malformed);
    }
    if buf.len() < len + 2 {
        return Err(ControlError::Incomplete);
    }
    Ok((buf[2], &buf[3..len + 2], len + 2))
}

/// Pointer images are capped at this size (larger ones are scaled down by the
/// host) so a shape fits one control frame.
pub const CURSOR_MAX_DIM: u16 = 96;
const KIND_CURSOR_SHAPE: u8 = 8;

/// Host -> client pointer shape: straight (non-premultiplied) RGBA, rows top
/// to bottom, hotspot in pixels from the top-left. Sent when it changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorShape<'a> {
    pub serial: u32,
    pub width: u16,
    pub height: u16,
    pub hot_x: u16,
    pub hot_y: u16,
    pub rgba: &'a [u8],
}

impl<'a> CursorShape<'a> {
    const HEADER: usize = 12;

    fn valid(&self) -> bool {
        (1..=CURSOR_MAX_DIM).contains(&self.width)
            && (1..=CURSOR_MAX_DIM).contains(&self.height)
            && self.rgba.len() == self.width as usize * self.height as usize * 4
    }

    /// Appends the encoded frame to `out`. False (nothing written) if invalid.
    pub fn encode(&self, out: &mut Vec<u8>) -> bool {
        if !self.valid() {
            return false;
        }
        let len = 1 + Self::HEADER + self.rgba.len();
        out.extend_from_slice(&(len as u16).to_be_bytes());
        out.push(KIND_CURSOR_SHAPE);
        out.extend_from_slice(&self.serial.to_be_bytes());
        for v in [self.width, self.height, self.hot_x, self.hot_y] {
            out.extend_from_slice(&v.to_be_bytes());
        }
        out.extend_from_slice(self.rgba);
        true
    }

    fn decode_body(b: &'a [u8]) -> Option<Self> {
        if b.len() < Self::HEADER {
            return None;
        }
        let u16_at = |i: usize| u16::from_be_bytes([b[i], b[i + 1]]);
        let c = Self {
            serial: u32::from_be_bytes(b[0..4].try_into().ok()?),
            width: u16_at(4),
            height: u16_at(6),
            hot_x: u16_at(8),
            hot_y: u16_at(10),
            rgba: &b[Self::HEADER..],
        };
        c.valid().then_some(c)
    }
}

// Message types in use: 1-7, 8 (pointer shape), 9-10, 11-14 (pairing),
// 15-16, 17-21 (clipboard and files), 22 (receiver report).
const KIND_CLIP: u8 = 17;
const KIND_FILE_DATA: u8 = 18;
const KIND_FILE_CANCEL: u8 = 19;
const KIND_FILE_REQUEST: u8 = 20;
const KIND_FILE_RATE: u8 = 21;
/// Host -> viewer on a results-only connection: UTF-8 text, in chunks of up
/// to [`RESULTS_CHUNK`] bytes; an empty one ends it (v16).
const KIND_RESULTS: u8 = 24;
pub const RESULTS_CHUNK: usize = 16_000;

/// Appends `text` as `Results` frames, then the empty one that ends it.
pub fn encode_results(text: &[u8], out: &mut Vec<u8>) {
    for c in text.chunks(RESULTS_CHUNK).chain(std::iter::once(&[][..])) {
        out.extend_from_slice(&((c.len() + 1) as u16).to_be_bytes());
        out.push(KIND_RESULTS);
        out.extend_from_slice(c);
    }
}
/// Bytes of clipboard data per chunk (well inside a 64 KB frame).
pub const CLIP_CHUNK: usize = 60_000;

/// Either way: one chunk of a clipboard item (`clipboard.rs`). `id` names
/// the item, `total` is its size, `offset` where this chunk's `data` goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipChunk<'a> {
    pub id: u32,
    pub kind: u8,
    pub total: u32,
    pub offset: u32,
    pub data: &'a [u8],
}

impl<'a> ClipChunk<'a> {
    const HEADER: usize = 13;

    /// Appends the encoded frame to `out`. False (nothing written) if the
    /// chunk is too big for a frame.
    pub fn encode(&self, out: &mut Vec<u8>) -> bool {
        if self.data.len() > CLIP_CHUNK {
            return false;
        }
        let len = 1 + Self::HEADER + self.data.len();
        out.extend_from_slice(&(len as u16).to_be_bytes());
        out.push(KIND_CLIP);
        out.extend_from_slice(&self.id.to_be_bytes());
        out.push(self.kind);
        out.extend_from_slice(&self.total.to_be_bytes());
        out.extend_from_slice(&self.offset.to_be_bytes());
        out.extend_from_slice(self.data);
        true
    }

    fn decode_body(b: &'a [u8]) -> Option<Self> {
        if b.len() < Self::HEADER {
            return None;
        }
        let u32_at = |i: usize| u32::from_be_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        Some(Self {
            id: u32_at(0),
            kind: b[4],
            total: u32_at(5),
            offset: u32_at(9),
            data: &b[Self::HEADER..],
        })
    }
}

/// Either way: part of a copied file (`clipboard.rs`). `id` is the
/// transfer (its file list came as a `CLIP_FILES` item with that id),
/// `index` the file in that list, `offset` where `data` goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileData<'a> {
    pub id: u32,
    pub index: u32,
    pub offset: u64,
    pub data: &'a [u8],
}

impl<'a> FileData<'a> {
    const HEADER: usize = 16;

    /// Appends the encoded frame to `out`. False if `data` is too big.
    pub fn encode(&self, out: &mut Vec<u8>) -> bool {
        if self.data.len() > CLIP_CHUNK {
            return false;
        }
        let len = 1 + Self::HEADER + self.data.len();
        out.extend_from_slice(&(len as u16).to_be_bytes());
        out.push(KIND_FILE_DATA);
        out.extend_from_slice(&self.id.to_be_bytes());
        out.extend_from_slice(&self.index.to_be_bytes());
        out.extend_from_slice(&self.offset.to_be_bytes());
        out.extend_from_slice(self.data);
        true
    }

    fn decode_body(b: &'a [u8]) -> Option<Self> {
        if b.len() < Self::HEADER {
            return None;
        }
        Some(Self {
            id: u32::from_be_bytes(b[0..4].try_into().ok()?),
            index: u32::from_be_bytes(b[4..8].try_into().ok()?),
            offset: u64::from_be_bytes(b[8..16].try_into().ok()?),
            data: &b[Self::HEADER..],
        })
    }
}

/// Appends a `FileCancel` frame: the sender gave up on transfer `id` (the
/// files changed, couldn't be read, or something newer was copied).
pub fn encode_file_cancel(id: u32, out: &mut Vec<u8>) {
    out.extend_from_slice(&5u16.to_be_bytes());
    out.push(KIND_FILE_CANCEL);
    out.extend_from_slice(&id.to_be_bytes());
}

/// Appends a `FileRequest` frame: something was pasted, send what offer
/// `id` stands for (files or a picture).
pub fn encode_file_request(id: u32, out: &mut Vec<u8>) {
    out.extend_from_slice(&5u16.to_be_bytes());
    out.push(KIND_FILE_REQUEST);
    out.extend_from_slice(&id.to_be_bytes());
}

/// Appends a `FileRate` frame: file data to this side may go at up to
/// `bytes_per_s` (the viewer steers it from how its picture is doing).
pub fn encode_file_rate(bytes_per_s: u32, out: &mut Vec<u8>) {
    out.extend_from_slice(&5u16.to_be_bytes());
    out.push(KIND_FILE_RATE);
    out.extend_from_slice(&bytes_per_s.to_be_bytes());
}

/// Any control-channel message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Message<'a> {
    Control(Control),
    Cursor(CursorShape<'a>),
    Clip(ClipChunk<'a>),
    FileData(FileData<'a>),
    /// The transfer with this id stopped part-way: drop what arrived.
    FileCancel(u32),
    /// Pasted: send the contents of offer `id`.
    FileRequest(u32),
    /// Viewer -> host: file data may go at up to this many bytes/s.
    FileRate(u32),
    /// Host -> viewer: a chunk of session results (empty: the end).
    Results(&'a [u8]),
    /// `PAIR_*` kind and its body.
    Pair {
        kind: u8,
        body: &'a [u8],
    },
}

impl<'a> Message<'a> {
    pub fn decode(buf: &'a [u8]) -> Result<(Self, usize), ControlError> {
        let (kind, b, used) = decode_frame(buf)?;
        let m = if kind == KIND_CURSOR_SHAPE {
            Message::Cursor(CursorShape::decode_body(b).ok_or(ControlError::Malformed)?)
        } else if kind == KIND_CLIP {
            Message::Clip(ClipChunk::decode_body(b).ok_or(ControlError::Malformed)?)
        } else if kind == KIND_FILE_DATA {
            Message::FileData(FileData::decode_body(b).ok_or(ControlError::Malformed)?)
        } else if kind == KIND_FILE_CANCEL || kind == KIND_FILE_REQUEST || kind == KIND_FILE_RATE {
            let v = u32::from_be_bytes(b.try_into().map_err(|_| ControlError::Malformed)?);
            match kind {
                KIND_FILE_CANCEL => Message::FileCancel(v),
                KIND_FILE_REQUEST => Message::FileRequest(v),
                _ => Message::FileRate(v),
            }
        } else if kind == KIND_RESULTS {
            if b.len() > RESULTS_CHUNK {
                return Err(ControlError::Malformed);
            }
            Message::Results(b)
        } else if (PAIR_START..=PAIR_CONFIRM).contains(&kind) {
            if !pair_body_ok(kind, b.len()) {
                return Err(ControlError::Malformed);
            }
            Message::Pair { kind, body: b }
        } else {
            Message::Control(Control::decode_body(kind, b)?)
        };
        Ok((m, used))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nack_round_trip() {
        let mut b = [0u8; NACK_HEADER + 2 * NACK_MAX];
        let n = Nack::encode(7, 0xDEAD_BEEF, &[3, 900, 65_000], &mut b);
        let k = Nack::decode(&b[..n]).unwrap();
        assert_eq!((k.session_id, k.frame_id), (7, 0xDEAD_BEEF));
        assert_eq!(k.indices().collect::<Vec<_>>(), vec![3, 900, 65_000]);
        assert!(!k.whole_frame());
        let n = Nack::encode(7, 1, &[], &mut b);
        assert!(Nack::decode(&b[..n]).unwrap().whole_frame());
        // Too many indices are cut to NACK_MAX; bad lengths are refused.
        let many: Vec<u16> = (0..300).collect();
        let n = Nack::encode(7, 1, &many, &mut b);
        assert_eq!(Nack::decode(&b[..n]).unwrap().indices().count(), NACK_MAX);
        assert!(Nack::decode(&b[..n - 1]).is_none());
        assert!(decode_punch(&b[..8]).is_none());
    }

    #[test]
    fn results_come_in_chunks_and_end_empty() {
        let text = "x".repeat(RESULTS_CHUNK * 2 + 5);
        let mut buf = Vec::new();
        encode_results(text.as_bytes(), &mut buf);
        let (mut got, mut at, mut ended) = (Vec::new(), 0, false);
        while at < buf.len() {
            let (m, n) = Message::decode(&buf[at..]).unwrap();
            at += n;
            match m {
                Message::Results([]) => ended = true,
                Message::Results(b) => got.extend_from_slice(b),
                other => panic!("{other:?}"),
            }
        }
        assert!(ended);
        assert_eq!(got, text.as_bytes());
    }

    #[test]
    fn control_round_trip() {
        let msgs = [
            Control::Hello {
                version: PROTOCOL_VERSION,
                display_w: 2940,
                display_h: 1912,
                refresh_hz: 120,
                scale_pct: 200,
                caps: CAP_HEVC_444,
                mode: MODE_FIT_MORE_SPACE,
                seen_count: 2,
                seen_by: {
                    let mut s = [[0u8; 8]; MAX_SEEN_BY];
                    s[0] = [1, 2, 3, 4, 5, 6, 7, 8];
                    s[1] = [9; 8];
                    s
                },
            },
            Control::SetMode {
                mode: MODE_FIT,
                allow_444: false,
            },
            Control::ReceiverReport {
                expected: 1234,
                missing: 56,
            },
            Control::VideoRate {
                bits_per_s: 42_000_000,
            },
            Control::Tune {
                key: TUNE_STILL_QP,
                value: 16,
            },
            Control::FrameCap { hz: 82 },
            Control::Pace {
                period_ns: 6_060_606,
                shift_us: -1_234,
            },
            Control::LostFrames {
                good_capture_us: 123_456_789_012,
            },
            Control::Sound {
                mode: SOUND_MODE_HOST,
            },
            Control::TestRequest {
                id: 0xdead_beef,
                addr: std::net::Ipv4Addr::new(192, 168, 4, 25)
                    .to_ipv6_mapped()
                    .octets(),
                port: 47800,
                seconds: 600,
                flags: TEST_SCORECARD | TEST_SOUND_STEADY,
                pauses: 2,
                view: 255,
            },
            Control::TestReply { code: TEST_BUSY },
            Control::HostWake {
                count: 2,
                addrs: [
                    crate::wake::WakeAddr {
                        mac: [1, 2, 3, 4, 5, 6],
                        kind: crate::wake::WAKE_WIRED,
                    },
                    crate::wake::WakeAddr {
                        mac: [0xa, 0xb, 0xc, 0xd, 0xe, 0xf],
                        kind: crate::wake::WAKE_WIFI,
                    },
                    Default::default(),
                    Default::default(),
                ],
            },
            Control::StreamChange {
                info: StreamInfo {
                    codec: 1,
                    chroma: 1,
                    width: 2560,
                    height: 1440,
                    fps: 60,
                    mode: MODE_FIT,
                },
            },
            Control::Welcome {
                version: PROTOCOL_VERSION,
                info: StreamInfo {
                    codec: 1,
                    chroma: 1,
                    width: 2560,
                    height: 1440,
                    fps: 165,
                    mode: MODE_HOST_SCREEN,
                },
                udp_port: 47800,
                session_id: 0xA1B2_C3D4,
                host_os: HOST_OS_MAC,
                host_caps: HOST_CAP_VIEW_MODES | HOST_CAP_444,
            },
            Control::Reject {
                reason: REJECT_BUSY,
            },
            Control::Ping {
                seq: 7,
                client_ts: u64::MAX - 1,
            },
            Control::Pong {
                seq: 7,
                client_ts: 1,
                host_ts: 2,
            },
            Control::KeyframeRequest,
            Control::Bye,
            Control::CursorVisible {
                visible: true,
                captured: false,
            },
            Control::CursorVisible {
                visible: false,
                captured: true,
            },
            Control::HostNotice {
                code: NOTICE_INPUT_BLOCKED_ELEVATED,
            },
        ];
        // All messages back to back in one stream, as on TCP.
        let mut stream = Vec::new();
        let mut buf = [0u8; CONTROL_MAX];
        for m in &msgs {
            let n = m.encode(&mut buf);
            stream.extend_from_slice(&buf[..n]);
        }
        let mut rest = &stream[..];
        for m in &msgs {
            // A partial message is reported as incomplete, not malformed.
            assert_eq!(Control::decode(&rest[..1]), Err(ControlError::Incomplete));
            let (got, used) = Control::decode(rest).unwrap();
            assert_eq!(&got, m);
            rest = &rest[used..];
        }
        assert!(rest.is_empty());
    }

    #[test]
    fn control_rejects_garbage() {
        assert_eq!(Control::decode(&[0, 1, 99]), Err(ControlError::Malformed));
        // Ping with a short body.
        assert_eq!(
            Control::decode(&[0, 3, 4, 0, 0]),
            Err(ControlError::Malformed)
        );
        // Length says 65535 bytes follow: just incomplete.
        assert_eq!(
            Control::decode(&[0xff, 0xff]),
            Err(ControlError::Incomplete)
        );
        assert_eq!(Control::decode(&[0, 0]), Err(ControlError::Malformed));
    }

    #[test]
    fn cursor_shape_round_trip() {
        let rgba: Vec<u8> = (0..32 * 48 * 4).map(|i| i as u8).collect();
        let c = CursorShape {
            serial: 9,
            width: 32,
            height: 48,
            hot_x: 3,
            hot_y: 40,
            rgba: &rgba,
        };
        let mut buf = Vec::new();
        assert!(c.encode(&mut buf));
        let mut small = [0u8; CONTROL_MAX];
        let n = Control::Bye.encode(&mut small);
        buf.extend_from_slice(&small[..n]);
        let (m, used) = Message::decode(&buf).unwrap();
        assert_eq!(m, Message::Cursor(c));
        assert_eq!(
            Message::decode(&buf[used..]).unwrap().0,
            Message::Control(Control::Bye)
        );
        // Wrong pixel count, oversize, and a cursor frame via Control::decode.
        let bad = CursorShape {
            rgba: &rgba[4..],
            ..c
        };
        assert!(!bad.encode(&mut Vec::new()));
        let big = CursorShape { width: 200, ..c };
        assert!(!big.encode(&mut Vec::new()));
        assert_eq!(Control::decode(&buf), Err(ControlError::Malformed));
    }

    #[test]
    fn pair_messages_round_trip() {
        let mut buf = Vec::new();
        assert!(encode_pair(PAIR_START, b"Simon's Mac", &mut buf));
        assert!(encode_pair(PAIR_PAKE, &[7; 33], &mut buf));
        assert!(encode_pair(PAIR_CONFIRM, &[9; 32], &mut buf));
        assert!(!encode_pair(PAIR_PAKE, &[7; 32], &mut buf));
        assert!(!encode_pair(PAIR_READY, &[b'x'; 64], &mut buf));
        let (m, n) = Message::decode(&buf).unwrap();
        assert_eq!(
            m,
            Message::Pair {
                kind: PAIR_START,
                body: b"Simon's Mac"
            }
        );
        let (m, n2) = Message::decode(&buf[n..]).unwrap();
        assert!(matches!(m, Message::Pair { kind: PAIR_PAKE, body } if body == [7; 33]));
        let (m, _) = Message::decode(&buf[n + n2..]).unwrap();
        assert!(matches!(
            m,
            Message::Pair {
                kind: PAIR_CONFIRM,
                ..
            }
        ));
        // Wrong length for the kind.
        assert_eq!(
            Message::decode(&[0, 3, PAIR_PAKE, 1, 2]),
            Err(ControlError::Malformed)
        );
    }

    #[test]
    fn frame_info_and_punch() {
        let fi = FrameInfo {
            encode_us: 3_210,
            frame_len: 54_600,
            input_seq: 77,
        };
        assert_eq!(FrameInfo::from_bytes(&fi.to_bytes()), Some(fi));
        assert_eq!(FrameInfo::from_bytes(&[0; 11]), None);
        assert_eq!(decode_punch(&encode_punch(42)), Some(42));
        assert_eq!(decode_punch(b"GLPX\0\0\0\x2a"), None);
    }

    fn sample() -> VideoPacketHeader {
        VideoPacketHeader {
            stream_id: 1,
            flags: FLAG_IDR | FLAG_REFINEMENT,
            frame_id: 0xDEAD_BEEF,
            packet_index: 41,
            packet_count: 42,
            fec_groups: 2,
            fec_parity: 3,
            capture_ts_us: 0x0123_4567_89AB_CDEF,
        }
    }

    #[test]
    fn header_round_trip() {
        let mut buf = [0u8; 1400];
        sample().encode(&mut buf).unwrap();
        assert_eq!(VideoPacketHeader::decode(&buf).unwrap(), sample());
    }

    #[test]
    fn header_is_big_endian_on_the_wire() {
        let mut buf = [0u8; VideoPacketHeader::SIZE];
        sample().encode(&mut buf).unwrap();
        assert_eq!(&buf[4..8], &[0xDE, 0xAD, 0xBE, 0xEF]);
        assert_eq!(&buf[8..12], &[0, 41, 0, 42]);
    }

    #[test]
    fn rejects_short_buffers() {
        let mut buf = [0u8; VideoPacketHeader::SIZE - 1];
        assert_eq!(sample().encode(&mut buf), Err(HeaderError::TooShort));
        assert_eq!(VideoPacketHeader::decode(&buf), Err(HeaderError::TooShort));
    }

    #[test]
    fn rejects_wrong_version() {
        let mut buf = [0u8; VideoPacketHeader::SIZE];
        sample().encode(&mut buf).unwrap();
        buf[0] = PROTOCOL_VERSION.wrapping_add(1);
        assert_eq!(
            VideoPacketHeader::decode(&buf),
            Err(HeaderError::BadVersion(PROTOCOL_VERSION.wrapping_add(1)))
        );
    }

    #[test]
    fn rejects_bad_index() {
        let mut buf = [0u8; VideoPacketHeader::SIZE];
        let mut h = sample();
        h.packet_index = h.packet_count + 5; // the last parity packet: fine
        h.encode(&mut buf).unwrap();
        h.packet_index = h.packet_count + 6; // past it
        assert_eq!(h.encode(&mut buf), Err(HeaderError::BadIndex));
        sample().encode(&mut buf).unwrap();
        buf[10..12].copy_from_slice(&0u16.to_be_bytes());
        assert_eq!(VideoPacketHeader::decode(&buf), Err(HeaderError::BadIndex));
    }
}
