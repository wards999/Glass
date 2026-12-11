//! Audio (M4b, ADR 0025): the host's sound to the viewer, never broken or
//! choppy (the user's rule, ADR 0018).
//!
//! - **Opus** (libopus), 48 kHz stereo, 10 ms frames, restricted low-delay
//!   mode, 192 kbps: music quality, ~5 ms codec delay.
//! - **Redundancy:** each datagram carries the newest frame and the
//!   [`REDUNDANCY`] before it, so a lost datagram, or two in a row, costs
//!   nothing and adds no delay. Longer gaps are asked for again
//!   ([`AudioNack`]); the host keeps [`HISTORY`] frames.
//! - **Playout:** decoded audio goes into a lock-free ring ([`PcmRing`])
//!   that the device's callback reads. [`AudioReceiver::tick`] keeps the
//!   ring at a target depth (adaptive, 20–80 ms), conceals a frame that
//!   really didn't come (Opus PLC, never a click), and follows clock drift
//!   between the two machines by resampling a fraction of a percent, never
//!   by dropping or repeating audio.
//!
//! Datagram (inside the session's seal):
//!
//! | offset | size | field |
//! |---|---|---|
//! | 0 | 4 | `"GLAU"` |
//! | 4 | 4 | seq of the newest frame |
//! | 8 | 8 | its capture time (host clock, µs) |
//! | 16 | 1 | n frames, newest first (frame k is seq − k) |
//! | 17 | … | n × (len u16, Opus bytes) |

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
/// Samples per channel in one 10 ms frame.
pub const FRAME_SAMPLES: usize = 480;
/// Interleaved samples in one frame.
pub const FRAME_LEN: usize = FRAME_SAMPLES * CHANNELS;
pub const FRAME_US: u64 = 10_000;
pub const BITRATE: i32 = 192_000;
/// Earlier frames repeated in each datagram.
/// (3: three datagrams lost in a row cost nothing, with no wait for a
/// resend. With 2, 5 % loss concealed a frame about once a minute once the
/// buffer stopped hiding ~20 ms of extra delay, m4b-test2.)
pub const REDUNDANCY: usize = 3;
/// Largest Opus frame kept (bytes): 10 ms at 192 kbps is ~240.
pub const MAX_OPUS: usize = 600;
/// Frames the host keeps for resends (640 ms).
pub const HISTORY: usize = 64;
pub const AUDIO_MAGIC: [u8; 4] = *b"GLAU";
const HEADER: usize = 17;
/// The output buffer's size; a datagram is cut to [`WIRE_LIMIT`].
pub const MAX_DATAGRAM: usize = HEADER + (REDUNDANCY + 1) * (2 + MAX_OPUS);
/// Largest datagram before sealing (fits the media socket's 1400 bytes
/// sealed): older copies are left out rather than go over it.
pub const WIRE_LIMIT: usize = crate::packet::MAX_DATAGRAM;

/// A received audio datagram.
#[derive(Debug, Clone, Copy)]
pub struct AudioPacket<'a> {
    pub seq: u32,
    pub capture_ts_us: u64,
    n: u8,
    body: &'a [u8],
}

pub fn is_audio(b: &[u8]) -> bool {
    b.len() >= HEADER && b[0..4] == AUDIO_MAGIC
}

impl<'a> AudioPacket<'a> {
    pub fn decode(b: &'a [u8]) -> Option<Self> {
        if !is_audio(b) {
            return None;
        }
        let p = Self {
            seq: u32::from_be_bytes(b[4..8].try_into().ok()?),
            capture_ts_us: u64::from_be_bytes(b[8..16].try_into().ok()?),
            n: b[16],
            body: &b[HEADER..],
        };
        // Every frame must fit.
        (p.frames().count() == p.n as usize).then_some(p)
    }

    /// (seq, Opus bytes), newest first.
    pub fn frames(&self) -> impl Iterator<Item = (u32, &'a [u8])> + 'a {
        let (mut rest, seq, n) = (self.body, self.seq, self.n);
        (0..n as u32).map_while(move |k| {
            let len = u16::from_be_bytes([*rest.first()?, *rest.get(1)?]) as usize;
            let f = rest.get(2..2 + len)?;
            rest = &rest[2 + len..];
            Some((seq.wrapping_sub(k), f))
        })
    }
}

/// Writes a datagram: `frames` newest first, the first being `seq`.
fn encode_packet(seq: u32, ts: u64, frames: &[&[u8]], out: &mut [u8]) -> usize {
    out[0..4].copy_from_slice(&AUDIO_MAGIC);
    out[4..8].copy_from_slice(&seq.to_be_bytes());
    out[8..16].copy_from_slice(&ts.to_be_bytes());
    out[16] = frames.len() as u8;
    let mut at = HEADER;
    for f in frames {
        out[at..at + 2].copy_from_slice(&(f.len() as u16).to_be_bytes());
        out[at + 2..at + 2 + f.len()].copy_from_slice(f);
        at += 2 + f.len();
    }
    at
}

#[derive(Clone, Copy)]
struct Kept {
    seq: u32,
    len: usize,
    data: [u8; MAX_OPUS],
}

impl Kept {
    const EMPTY: Self = Self {
        seq: u32::MAX,
        len: 0,
        data: [0; MAX_OPUS],
    };
}

/// The host's side: encodes 10 ms frames and builds datagrams. No
/// allocation after construction.
pub struct AudioSender {
    enc: opus::Encoder,
    seq: u32,
    kept: Box<[Kept; HISTORY]>,
    out: [u8; MAX_DATAGRAM],
}

impl AudioSender {
    pub fn new() -> Result<Self, String> {
        let e = |e: opus::Error| format!("Opus encoder: {e}");
        let mut enc = opus::Encoder::new(
            SAMPLE_RATE,
            opus::Channels::Stereo,
            opus::Application::LowDelay,
        )
        .map_err(e)?;
        enc.set_bitrate(opus::Bitrate::Bits(BITRATE)).map_err(e)?;
        enc.set_vbr(true).map_err(e)?;
        enc.set_vbr_constraint(true).map_err(e)?;
        enc.set_complexity(8).map_err(e)?;
        Ok(Self {
            enc,
            seq: 0,
            kept: Box::new([Kept::EMPTY; HISTORY]),
            out: [0; MAX_DATAGRAM],
        })
    }

    /// Encodes one frame ([`FRAME_LEN`] interleaved samples, −1..1) captured
    /// at `capture_ts_us`, and returns the datagram to seal and send.
    pub fn frame(&mut self, pcm: &[f32], capture_ts_us: u64) -> Result<&[u8], String> {
        let seq = self.seq;
        self.seq = self.seq.wrapping_add(1);
        let slot = &mut self.kept[seq as usize % HISTORY];
        let len = self
            .enc
            .encode_float(&pcm[..FRAME_LEN], &mut slot.data)
            .map_err(|e| format!("Opus encode: {e}"))?;
        slot.seq = seq;
        slot.len = len;
        let mut frames: [&[u8]; REDUNDANCY + 1] = [&[]; REDUNDANCY + 1];
        let mut n = 0;
        let mut size = HEADER;
        for k in 0..=REDUNDANCY as u32 {
            let s = seq.wrapping_sub(k);
            let kept = &self.kept[s as usize % HISTORY];
            if kept.seq != s {
                break; // the stream's first frames
            }
            size += 2 + kept.len;
            if size > WIRE_LIMIT && n > 0 {
                break; // the newest always goes; older copies only if they fit
            }
            frames[n] = &kept.data[..kept.len];
            n += 1;
        }
        let len = encode_packet(seq, capture_ts_us, &frames[..n], &mut self.out);
        Ok(&self.out[..len])
    }

    /// A datagram with frame `seq` alone, if still kept (for a NACK).
    pub fn resend(&mut self, seq: u32) -> Option<&[u8]> {
        let kept = &self.kept[seq as usize % HISTORY];
        if kept.seq != seq {
            return None;
        }
        let f: &[u8] = &kept.data[..kept.len];
        let len = encode_packet(seq, 0, &[f], &mut self.out);
        Some(&self.out[..len])
    }
}

/// Decoded audio between the receiver and the device callback: one writer
/// (the receiver), one reader (the device). Lock-free; the callback never
/// waits.
pub struct PcmRing {
    buf: Box<[UnsafeCell<f32>]>,
    /// Samples written and read so far (each only grows).
    head: AtomicUsize,
    tail: AtomicUsize,
    /// The reader found too little while sound was playing.
    underruns: AtomicU64,
    /// Sound is playing (a stream is on), so running dry is a glitch.
    active: AtomicBool,
    /// The device has started reading (until then nothing queues up).
    reading: AtomicBool,
}

// SAFETY: one writer and one reader, coordinated by head/tail with
// acquire/release ordering; a sample is only read after it was published.
unsafe impl Sync for PcmRing {}
unsafe impl Send for PcmRing {}

impl PcmRing {
    pub fn new(samples: usize) -> Self {
        Self {
            buf: (0..samples).map(|_| UnsafeCell::new(0.0)).collect(),
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            underruns: AtomicU64::new(0),
            active: AtomicBool::new(false),
            reading: AtomicBool::new(false),
        }
    }

    /// Samples waiting to be played.
    pub fn level(&self) -> usize {
        self.head.load(Ordering::Acquire) - self.tail.load(Ordering::Acquire)
    }

    /// The one writer: as much of `data` as fits (samples taken).
    pub fn write(&self, data: &[f32]) -> usize {
        let cap = self.buf.len();
        let head = self.head.load(Ordering::Relaxed);
        let free = cap - (head - self.tail.load(Ordering::Acquire));
        let n = data.len().min(free);
        for (i, &v) in data[..n].iter().enumerate() {
            // SAFETY: slots between head and tail+cap belong to the writer.
            unsafe { *self.buf[(head + i) % cap].get() = v };
        }
        self.head.store(head + n, Ordering::Release);
        n
    }

    /// The device's callback: fills `out` (interleaved) at `gain`, with
    /// silence for what isn't there. Never blocks or allocates.
    pub fn read(&self, out: &mut [f32], gain: f32) -> usize {
        self.reading.store(true, Ordering::Relaxed);
        let cap = self.buf.len();
        let tail = self.tail.load(Ordering::Relaxed);
        let have = self.head.load(Ordering::Acquire) - tail;
        let n = out.len().min(have);
        for (i, o) in out[..n].iter_mut().enumerate() {
            // SAFETY: slots between tail and head were published by the writer.
            *o = unsafe { *self.buf[(tail + i) % cap].get() } * gain;
        }
        out[n..].fill(0.0);
        self.tail.store(tail + n, Ordering::Release);
        if n < out.len() && self.active.load(Ordering::Relaxed) {
            self.underruns.fetch_add(1, Ordering::Relaxed);
        }
        n
    }

    pub fn underruns(&self) -> u64 {
        self.underruns.load(Ordering::Relaxed)
    }
}

/// Audio NACK, viewer -> host: `"GLNA"`, first missing seq u32, count u8.
pub const NACK_MAGIC: [u8; 4] = *b"GLNA";

pub fn encode_nack(first: u32, count: u8) -> [u8; 9] {
    let mut b = [0u8; 9];
    b[0..4].copy_from_slice(&NACK_MAGIC);
    b[4..8].copy_from_slice(&first.to_be_bytes());
    b[8] = count;
    b
}

pub fn decode_nack(b: &[u8]) -> Option<(u32, u8)> {
    (b.len() == 9 && b[0..4] == NACK_MAGIC)
        .then(|| (u32::from_be_bytes([b[4], b[5], b[6], b[7]]), b[8]))
}

/// What the viewer's audio did (for the results).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(C)]
pub struct AudioStats {
    /// Frames played from their own datagram, rebuilt from a later
    /// datagram's redundant copy, or resent after a NACK.
    pub frames: u64,
    pub from_redundancy: u64,
    pub from_resend: u64,
    pub nacks: u64,
    /// Frames that never came in time: concealed (Opus PLC, no click).
    pub concealed: u64,
    /// The device found the buffer empty while sound played (an audible gap).
    pub underruns: u64,
    /// Playout buffer: target and current depth (ms), and the drift
    /// correction (parts per million, + = playing faster).
    pub target_ms: u32,
    pub depth_ms: u32,
    pub drift_ppm: i32,
    /// From capture on the host to leaving this machine's buffer (ms,
    /// smoothed), once clocks are synced: the output device adds its own
    /// few ms. Compare with the picture's capture -> screen for A/V sync.
    pub latency_ms: u32,
    /// All the sound waiting to be played (ms): the decoded buffer plus
    /// frames not yet decoded. This, not the buffer alone, is held at the
    /// target (m4b-test1: frames queued while the Mac's output started,
    /// and the sound stayed half a second behind the picture).
    pub queued_ms: u32,
    /// Sound skipped to catch up (ms): after the output was late to start,
    /// or a stall left more than the target waiting.
    pub skipped_ms: u64,
    /// Pauses in the sound's arrival (it comes every 10 ms): over 30 ms,
    /// over 60 ms, and the longest (ms). A Mac's Wi-Fi leaves its channel
    /// now and then (AirDrop/Handoff), holding packets back (2026-12-02:
    /// 121 gaps in 6.5 min on the Mac, no packets lost).
    pub arrival_pauses_30: u32,
    pub arrival_pauses_60: u32,
    pub arrival_pause_max_ms: u32,
    /// The steadier buffer was on at the end (`AudioReceiver::set_steady`,
    /// or chosen by auto).
    pub steady: bool,
    /// Auto (a trial): the buffer chose between the two itself, switching
    /// this many times.
    pub auto: bool,
    pub auto_switches: u32,
}

/// The viewer's results line (the same on both platforms).
pub fn describe(s: &AudioStats) -> String {
    if s.frames == 0 && s.concealed == 0 {
        return "sound (M4b): none came".into();
    }
    format!(
        "sound (M4b): {} frames played ({} rebuilt from a later packet, {} resent; {} asks) | concealed {} | gaps {} | queued {} ms (target {}{}), skipped {} ms to catch up | drift {:+} ppm | latency {} ms + the output's | arrival paused over 30 ms {} times, over 60 ms {} (longest {} ms)",
        s.frames,
        s.from_redundancy,
        s.from_resend,
        s.nacks,
        s.concealed,
        s.underruns,
        s.queued_ms,
        s.target_ms,
        if s.auto {
            format!(
                ", automatic: {} now, switched {} times",
                if s.steady { "steadiest" } else { "lowest delay" },
                s.auto_switches
            )
        } else if s.steady {
            ", steadiest".to_string()
        } else {
            String::new()
        },
        s.skipped_ms,
        s.drift_ppm,
        s.latency_ms,
        s.arrival_pauses_30,
        s.arrival_pauses_60,
        s.arrival_pause_max_ms
    )
}

const SLOTS: usize = 64;
const START_TARGET_US: u64 = 30_000;
const MIN_TARGET_US: u64 = 20_000;
const MAX_TARGET_US: u64 = 50_000;
/// The steadier buffer (`set_steady`): up in bigger steps, to more, and
/// down only after a longer calm, for links that pause now and then.
const STEADY_STEP_US: u64 = 10_000;
const STEADY_MAX_US: u64 = 120_000;
const STEADY_CALM_US: u64 = 30_000_000;
/// Auto (`BUFFER_AUTO`, a trial): the steadier buffer from a second gap
/// this soon after the last one...
const AUTO_STEADY_WITHIN_US: u64 = 60_000_000;
/// ...and back to the lowest delay after this long without one.
const AUTO_LOWEST_AFTER_US: u64 = 120_000_000;

/// The sound buffer (`AudioReceiver::set_buffer`): as little as works,
/// steadier (more delay, fewer gaps), or chosen from the gaps as they come
/// (a trial).
pub const BUFFER_LOWEST: u8 = 0;
pub const BUFFER_STEADY: u8 = 1;
pub const BUFFER_AUTO: u8 = 2;

/// How much sound may be held to wait for a slow picture.
const SYNC_MAX_US: u64 = 80_000;
/// Conceal the next frame only when the buffer is this low and it hasn't come.
const LOW_WATER_US: u64 = 5_000;
/// A frame is overdue when nothing has come for this long (they come every
/// 10 ms).
const OVERDUE_US: u64 = 15_000;
/// More than this over the target waiting: skip to the newest sound (the
/// output was late to start, or a long stall). Less is played slightly
/// faster until it's gone ([`CATCH_UP_SPEED`]).
const MAX_EXCESS_US: u64 = 100_000;
/// Playing up to this much faster (2 %, about a third of a semitone,
/// briefly) to catch up a backlog: nothing dropped, nothing clicks.
const CATCH_UP_SPEED: f64 = 0.02;

#[derive(Clone, Copy)]
struct Slot {
    seq: u32,
    len: u16,
    /// How it came: 0 own datagram, 1 redundant copy, 2 resend.
    via: u8,
    /// Capture time on the host (µs; 0 if unknown, e.g. a resend).
    ts: u64,
    data: [u8; MAX_OPUS],
}

/// The viewer's side: frames in, steady audio out. Lives on the receiving
/// thread; the device reads [`Self::ring`].
pub struct AudioReceiver {
    dec: opus::Decoder,
    slots: Box<[Slot; SLOTS]>,
    next: Option<u32>,
    newest: Option<u32>,
    ring: Arc<PcmRing>,
    pcm: [f32; FRAME_LEN],
    out: Vec<f32>,
    target_us: u64,
    /// The margin for losses: up after a gap, down slowly when calm. The
    /// target is the larger of it and the picture-sync hold, so a change
    /// in the hold takes effect at once (m5-test2: after a rise the target
    /// came down 5 ms per 10 s and the sound stayed 34 ms late).
    loss_target_us: u64,
    /// Smoothed buffer depth (µs) and the resampling ratio from it.
    depth_avg: f64,
    ratio: f64,
    /// Resampler: the position within the current input frame, and the
    /// last sample of the previous frame (for interpolation).
    pos: f64,
    prev: [f32; CHANNELS],
    last_underruns: u64,
    calm_since_us: u64,
    nack_last: Option<(u32, u64)>,
    rtt_us: u32,
    last_push_us: u64,
    /// `host clock - local clock` (µs), once synced.
    clock_offset: Option<i64>,
    latency_avg: f64,
    /// Samples (per channel) still to fade in after a catch-up skip.
    fade_left: usize,
    /// The least the target may be (µs): set so the sound isn't ahead of
    /// a slower picture ([`Self::set_min_target`]).
    sync_floor_us: u64,
    /// The steadier buffer: the viewer's setting, or auto's choice.
    steady: bool,
    /// Auto chooses `steady` (`BUFFER_AUTO`).
    auto: bool,
    /// The last gap (µs, 0: none yet), for auto.
    last_gap_us: u64,
    pub stats: AudioStats,
}

impl AudioReceiver {
    pub fn new() -> Result<Self, String> {
        let dec = opus::Decoder::new(SAMPLE_RATE, opus::Channels::Stereo)
            .map_err(|e| format!("Opus decoder: {e}"))?;
        Ok(Self {
            dec,
            slots: Box::new(
                [Slot {
                    seq: u32::MAX,
                    len: 0,
                    via: 0,
                    ts: 0,
                    data: [0; MAX_OPUS],
                }; SLOTS],
            ),
            next: None,
            newest: None,
            // 200 ms of room, far more than the target ever is.
            ring: Arc::new(PcmRing::new(SAMPLE_RATE as usize / 5 * CHANNELS)),
            pcm: [0.0; FRAME_LEN],
            out: Vec::with_capacity(FRAME_LEN * 2),
            target_us: START_TARGET_US,
            loss_target_us: START_TARGET_US,
            depth_avg: 0.0,
            ratio: 1.0,
            pos: 0.0,
            prev: [0.0; CHANNELS],
            last_underruns: 0,
            calm_since_us: 0,
            nack_last: None,
            rtt_us: 0,
            last_push_us: 0,
            clock_offset: None,
            latency_avg: 0.0,
            fade_left: 0,
            sync_floor_us: MIN_TARGET_US,
            steady: false,
            auto: false,
            last_gap_us: 0,
            stats: AudioStats::default(),
        })
    }

    /// For the device's callback.
    pub fn ring(&self) -> Arc<PcmRing> {
        self.ring.clone()
    }

    pub fn set_rtt(&mut self, rtt_us: u32) {
        self.rtt_us = rtt_us;
    }

    /// Hold at least `us` of sound (20–80 ms): the viewer sets it so the
    /// sound plays when its picture shows, not before (sound early is more
    /// noticeable than late).
    pub fn set_min_target(&mut self, us: u64) {
        self.sync_floor_us = us.clamp(MIN_TARGET_US, SYNC_MAX_US);
    }

    /// The steadier buffer: grows in bigger steps after a gap, to 120 ms,
    /// and shrinks only after 30 s without one. More delay, fewer gaps.
    pub fn set_steady(&mut self, on: bool) {
        self.set_buffer(if on { BUFFER_STEADY } else { BUFFER_LOWEST });
    }

    /// `BUFFER_*`. Auto starts at the lowest delay, takes the steadier
    /// buffer when gaps come close together, and goes back after a long
    /// calm. Called each tick: only a change does anything.
    pub fn set_buffer(&mut self, mode: u8) {
        let auto = mode == BUFFER_AUTO;
        if auto != self.auto {
            self.auto = auto;
            self.stats.auto = auto;
            self.steady = false;
        }
        if !auto {
            self.steady = mode == BUFFER_STEADY;
        }
        self.stats.steady = self.steady;
    }

    /// A gap at `now_us`: auto takes the steadier buffer if the last one
    /// was recent.
    fn gap(&mut self, now_us: u64) {
        if self.auto
            && !self.steady
            && self.last_gap_us > 0
            && now_us.saturating_sub(self.last_gap_us) <= AUTO_STEADY_WITHIN_US
        {
            self.steady = true;
            self.stats.steady = true;
            self.stats.auto_switches += 1;
        }
        self.last_gap_us = now_us;
    }

    /// `host clock - local clock` (µs), for the latency measurement.
    pub fn set_clock_offset(&mut self, offset_us: Option<i64>) {
        self.clock_offset = offset_us;
    }

    /// A datagram from the host (`is_audio`), received at `now_us`.
    pub fn push(&mut self, b: &[u8], now_us: u64) {
        let Some(p) = AudioPacket::decode(b) else {
            return;
        };
        let resent = p.capture_ts_us == 0;
        for (k, (seq, f)) in p.frames().enumerate() {
            if f.len() > MAX_OPUS || self.next.is_some_and(|n| before(seq, n)) {
                continue;
            }
            let slot = &mut self.slots[seq as usize % SLOTS];
            if slot.seq == seq {
                continue; // already here
            }
            slot.seq = seq;
            slot.len = f.len() as u16;
            slot.via = if resent { 2 } else { u8::from(k > 0) };
            slot.ts = if resent {
                0
            } else {
                p.capture_ts_us.saturating_sub(k as u64 * FRAME_US)
            };
            slot.data[..f.len()].copy_from_slice(f);
            if self.newest.is_none_or(|n| before(n, seq)) {
                self.newest = Some(seq);
            }
        }
        if self.next.is_none() {
            self.next = Some(p.seq);
        }
        if self.last_push_us > 0 {
            let gap = now_us.saturating_sub(self.last_push_us);
            if gap > 30_000 {
                self.stats.arrival_pauses_30 += 1;
            }
            if gap > 60_000 {
                self.stats.arrival_pauses_60 += 1;
            }
            self.stats.arrival_pause_max_ms =
                self.stats.arrival_pause_max_ms.max((gap / 1_000) as u32);
        }
        self.last_push_us = now_us;
        self.ring.active.store(true, Ordering::Relaxed);
    }

    fn us(samples: usize) -> u64 {
        (samples / CHANNELS) as u64 * 1_000_000 / SAMPLE_RATE as u64
    }

    /// Keeps the ring at its target: decodes frames in order, conceals one
    /// that didn't come once the buffer runs low, asks for missing ones.
    /// Call every few ms (and after each `push`).
    pub fn tick(&mut self, now_us: u64, mut nack: impl FnMut(u32, u8)) {
        let Some(mut next) = self.next else {
            return;
        };
        // The host stopped sending (the session is ending, or sound is
        // off): running dry now isn't a glitch.
        if now_us.saturating_sub(self.last_push_us) > 100_000 {
            self.ring.active.store(false, Ordering::Relaxed);
        }
        // Missing frames with newer ones here: ask once a round trip.
        if let Some(newest) = self.newest.filter(|&n| before(next, n)) {
            let missing = (0..newest.wrapping_sub(next).min(SLOTS as u32))
                .map(|k| next.wrapping_add(k))
                .find(|&s| self.slots[s as usize % SLOTS].seq != s);
            if let Some(first) = missing {
                let again = (self.rtt_us as u64 * 3 / 2).max(4_000);
                let due = match self.nack_last {
                    Some((s, t)) => s != first || now_us.saturating_sub(t) >= again,
                    None => true,
                };
                if due {
                    let count = (first..newest)
                        .take_while(|&s| self.slots[s as usize % SLOTS].seq != s)
                        .count()
                        .clamp(1, 32) as u8;
                    nack(first, count);
                    self.stats.nacks += 1;
                    self.nack_last = Some((first, now_us));
                }
            }
        }
        // Adapt the target: up at once after a gap, down slowly when calm,
        // never below what keeps the sound with the picture.
        let floor = self.sync_floor_us;
        let u = self.ring.underruns();
        if self.auto
            && self.steady
            && now_us.saturating_sub(self.last_gap_us) > AUTO_LOWEST_AFTER_US
        {
            self.steady = false;
            self.stats.steady = false;
            self.stats.auto_switches += 1;
        }
        if u > self.last_underruns {
            self.last_underruns = u;
            self.gap(now_us);
            // Small steps, quick to come back (m5-test4: 5 concealed and a
            // gap left 35 ms of margin, keeping the sound 18 ms behind).
            let (step, cap) = if self.steady {
                (STEADY_STEP_US, STEADY_MAX_US)
            } else {
                (5_000, MAX_TARGET_US)
            };
            self.loss_target_us = (self.loss_target_us + step).min(cap);
            self.calm_since_us = now_us;
        } else if now_us.saturating_sub(self.calm_since_us)
            > if self.steady {
                STEADY_CALM_US
            } else {
                5_000_000
            }
        {
            self.loss_target_us = self.loss_target_us.saturating_sub(5_000).max(MIN_TARGET_US);
            self.calm_since_us = now_us;
        }
        self.target_us = self.loss_target_us.max(floor);
        self.catch_up(next);
        next = self.next.unwrap_or(next);
        loop {
            let level = Self::us(self.ring.level());
            if level >= self.target_us {
                break;
            }
            let slot = &self.slots[next as usize % SLOTS];
            let here = slot.seq == next;
            let newer = self.newest.is_some_and(|n| before(next, n));
            let n = if here {
                let s = *slot;
                match s.via {
                    1 => self.stats.from_redundancy += 1,
                    2 => self.stats.from_resend += 1,
                    _ => {}
                }
                self.stats.frames += 1;
                // Played after what's already in the ring.
                if let (Some(off), true) = (self.clock_offset, s.ts != 0) {
                    let captured = crate::clock::host_to_local(s.ts, off);
                    let lat = (now_us + level).saturating_sub(captured) as f64;
                    self.latency_avg = if self.latency_avg == 0.0 {
                        lat
                    } else {
                        self.latency_avg + (lat - self.latency_avg) * 0.05
                    };
                    self.stats.latency_ms = (self.latency_avg / 1_000.0) as u32;
                }
                self.dec
                    .decode_float(&s.data[..s.len as usize], &mut self.pcm, false)
            } else if level <= LOW_WATER_US
                && (newer || now_us.saturating_sub(self.last_push_us) >= OVERDUE_US)
                && now_us.saturating_sub(self.last_push_us) < 100_000
            {
                // About to run dry and the frame is lost (a newer one is
                // here) or overdue: conceal rather than leave a gap. Not
                // when it's merely a little late (m4b-test2 concealed 45
                // frames that were on their way, and dropped them).
                // It really didn't come: conceal (Opus fades it in), no
                // click, and make room so the next burst is covered.
                self.stats.concealed += 1;
                let cap = if self.steady {
                    STEADY_MAX_US
                } else {
                    MAX_TARGET_US
                };
                self.loss_target_us = (self.loss_target_us + 2_000).min(cap);
                self.target_us = self.loss_target_us.max(self.sync_floor_us);
                self.calm_since_us = now_us;
                self.dec.decode_float(&[], &mut self.pcm, false)
            } else {
                break; // wait for it
            };
            let n = n.unwrap_or(0).min(FRAME_SAMPLES);
            next = next.wrapping_add(1);
            self.next = Some(next);
            let waiting = self.waiting_us(next);
            self.write_resampled(n, level, waiting);
        }
        let depth = Self::us(self.ring.level());
        self.stats.target_ms = (self.target_us / 1_000) as u32;
        self.stats.depth_ms = (depth / 1_000) as u32;
        self.stats.queued_ms = ((depth + self.waiting_us(next)) / 1_000) as u32;
        self.stats.underruns = self.ring.underruns();
        self.stats.drift_ppm = ((self.ratio - 1.0) * -1e6) as i32;
    }

    /// Frames from `next` that are here and could play now, up to the
    /// first missing one (µs). Frames behind a hole are only waiting for a
    /// resend or concealment (a few ms): counting them would speed up, or
    /// skip, exactly when the buffer needs its margin.
    fn waiting_us(&self, next: u32) -> u64 {
        let Some(n) = self.newest.filter(|&n| !before(n, next)) else {
            return 0;
        };
        let span = (n.wrapping_sub(next) as usize + 1).min(SLOTS);
        let here = (0..span as u32)
            .take_while(|&k| {
                let s = next.wrapping_add(k);
                self.slots[s as usize % SLOTS].seq == s
            })
            .count();
        here as u64 * FRAME_US
    }

    /// Never lets sound queue up behind the picture. Before the device
    /// reads, only the newest frames are kept; after, more than
    /// [`MAX_EXCESS_US`] over the target skips ahead to the newest, faded
    /// in so the jump doesn't click.
    fn catch_up(&mut self, next: u32) {
        let Some(newest) = self.newest else {
            return;
        };
        let level = Self::us(self.ring.level());
        let queued = level + self.waiting_us(next);
        let reading = self.ring.reading.load(Ordering::Relaxed);
        let limit = if reading {
            self.target_us + MAX_EXCESS_US
        } else {
            self.target_us
        };
        if queued <= limit {
            return;
        }
        // Keep enough undecoded frames to fill up to the target.
        let keep = self
            .target_us
            .saturating_sub(level)
            .div_ceil(FRAME_US)
            .max(1) as u32;
        let to = newest.wrapping_add(1).wrapping_sub(keep);
        if !before(next, to) {
            return;
        }
        let skipped = to.wrapping_sub(next) as u64;
        self.next = Some(to);
        if reading {
            self.stats.skipped_ms += skipped * FRAME_US / 1_000;
            self.fade_left = FRAME_SAMPLES;
        }
        // The drift control starts from here, not from the backlog.
        self.depth_avg = self.target_us as f64;
    }

    /// Writes `n` decoded samples per channel, resampled by the drift
    /// correction: a buffer fuller than the target plays a little faster
    /// (fewer samples), an emptier one a little slower, ±0.5 % at most.
    ///
    /// A backlog (frames left waiting after a repaired burst, or a host
    /// clock faster than this device's) plays up to 2 % faster until it's
    /// gone: skipping it would be a dropout, keeping it would put the sound
    /// behind the picture.
    fn write_resampled(&mut self, n: usize, level_us: u64, waiting_us: u64) {
        // All the sound waiting (decoded and not) is what puts the sound
        // behind the picture: hold it at the target. The decode loop keeps
        // the buffer itself full whenever frames are here, so this only
        // sets how fast it plays.
        let queued = (level_us + waiting_us) as f64;
        self.depth_avg += (queued - self.depth_avg) * 0.02;
        // Catch up only while the backlog is still there right now: the
        // average lags, and speeding on after it's gone thins the buffer
        // just before the next loss.
        let err = (queued.min(self.depth_avg) - self.target_us as f64) / 10_000.0;
        // Input samples per output sample: up to 2 % faster to catch up a
        // backlog (a third of a semitone, briefly), 0.5 % slower at most.
        self.ratio = 1.0 + (err * 0.01).clamp(-0.005, CATCH_UP_SPEED);
        self.out.clear();
        // Output sample j sits at input position pos + j*ratio, where -1
        // is the previous frame's last sample.
        while self.pos < n as f64 - 1.0 {
            let i = self.pos.floor();
            let t = (self.pos - i) as f32;
            let i = i as isize;
            for c in 0..CHANNELS {
                let a = if i < 0 {
                    self.prev[c]
                } else {
                    self.pcm[i as usize * CHANNELS + c]
                };
                let b = self.pcm[(i + 1) as usize * CHANNELS + c];
                self.out.push(a + (b - a) * t);
            }
            self.pos += self.ratio;
        }
        self.pos -= n as f64;
        // After a catch-up skip: fade in over 10 ms, no click.
        if self.fade_left > 0 {
            for (j, f) in self.out.chunks_mut(CHANNELS).enumerate() {
                let done = FRAME_SAMPLES - self.fade_left + j;
                if done >= FRAME_SAMPLES {
                    break;
                }
                let g = done as f32 / FRAME_SAMPLES as f32;
                for v in f {
                    *v *= g;
                }
            }
            self.fade_left = self.fade_left.saturating_sub(self.out.len() / CHANNELS);
        }
        if n > 0 {
            self.prev
                .copy_from_slice(&self.pcm[(n - 1) * CHANNELS..n * CHANNELS]);
        }
        self.ring.write(&self.out);
    }
}

/// Wrapping order: `a` before `b`.
fn before(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(frame: u32) -> Vec<f32> {
        (0..FRAME_SAMPLES)
            .flat_map(|i| {
                let t = (frame as usize * FRAME_SAMPLES + i) as f32 / SAMPLE_RATE as f32;
                let v = (t * 440.0 * std::f32::consts::TAU).sin() * 0.5;
                [v, v]
            })
            .collect()
    }

    #[test]
    fn packets_round_trip_with_redundancy() {
        let mut s = AudioSender::new().unwrap();
        let mut last = Vec::new();
        for f in 0..4 {
            last = s.frame(&tone(f), 1_000 + f as u64).unwrap().to_vec();
        }
        let p = AudioPacket::decode(&last).unwrap();
        assert_eq!((p.seq, p.capture_ts_us), (3, 1_003));
        let seqs: Vec<u32> = p.frames().map(|f| f.0).collect();
        assert_eq!(seqs, vec![3, 2, 1, 0]);
        assert!(last.len() <= WIRE_LIMIT, "{}", last.len());
        let r = s.resend(1).unwrap().to_vec();
        let p = AudioPacket::decode(&r).unwrap();
        assert_eq!((p.seq, p.capture_ts_us, p.frames().count()), (1, 0, 1));
        assert!(AudioPacket::decode(&last[..20]).is_none());
        assert_eq!(decode_nack(&encode_nack(77, 3)), Some((77, 3)));
    }

    /// Plays `frames` frames through a lossy link and a device reading in
    /// 5 ms pulls at `device_rate` × real time. `lose(seq)` drops the
    /// datagram carrying frame seq first.
    fn play(
        frames: u32,
        lose: impl Fn(u32) -> bool,
        device_rate: f64,
        nack: bool,
    ) -> (AudioStats, Vec<f32>) {
        play_from(frames, lose, device_rate, nack, 40)
    }

    /// As `play`, the device starting to read at `start_ms`.
    fn play_from(
        frames: u32,
        lose: impl Fn(u32) -> bool,
        device_rate: f64,
        nack: bool,
        start_ms: u64,
    ) -> (AudioStats, Vec<f32>) {
        let mut s = AudioSender::new().unwrap();
        let mut r = AudioReceiver::new().unwrap();
        r.set_rtt(4_000);
        r.set_clock_offset(Some(0));
        let ring = r.ring();
        let mut heard = Vec::new();
        let mut pull = [0f32; FRAME_LEN / 2];
        let mut asked: Vec<(u64, u32, u8)> = Vec::new();
        let mut device_t = 0.0f64;
        // 1 ms steps.
        for ms in 0..(frames as u64 * 10 + 300) {
            let now = ms * 1_000;
            if ms % 10 == 0 && ms / 10 < frames as u64 {
                let f = (ms / 10) as u32;
                let d = s.frame(&tone(f), now + 1).unwrap().to_vec();
                if !lose(f) {
                    r.push(&d, now);
                }
            }
            // Resends arrive a round trip later.
            for &(t, first, count) in asked.iter() {
                if t == now {
                    for q in first..first + count as u32 {
                        if let Some(d) = s.resend(q) {
                            let d = d.to_vec();
                            r.push(&d, now);
                        }
                    }
                }
            }
            r.tick(now, |first, count| {
                if nack {
                    asked.push((now + 4_000, first, count));
                }
            });
            // The device: a 5 ms pull whenever its clock says so.
            if ms > start_ms && ms < frames as u64 * 10 {
                device_t += device_rate;
            }
            if device_t >= 5.0 {
                device_t -= 5.0;
                let before_u = ring.underruns();
                let lvl = ring.level();
                ring.read(&mut pull, 1.0);
                if ring.underruns() > before_u && std::env::var("AUDIO_DEBUG").is_ok() {
                    eprintln!(
                        "underrun at {ms} ms, level was {lvl}, next {:?} newest {:?} target {}",
                        r.next, r.newest, r.target_us
                    );
                }
                heard.extend_from_slice(&pull);
            }
        }
        (r.stats, heard)
    }

    #[test]
    fn a_clean_link_plays_every_frame() {
        let (s, heard) = play(500, |_| false, 1.0, true);
        assert_eq!(
            (s.concealed, s.from_redundancy, s.nacks),
            (0, 0, 0),
            "{s:?}"
        );
        assert!(s.frames >= 490);
        let loud = heard.iter().filter(|v| v.abs() > 0.1).count();
        assert!(loud > heard.len() / 3, "{loud} of {}", heard.len());
    }

    #[test]
    fn redundancy_covers_two_lost_in_a_row() {
        // Every 7th and 8th datagram lost: redundancy rebuilds them all.
        let (s, _) = play(500, |f| f % 50 == 7 || f % 50 == 8, 1.0, false);
        assert_eq!(s.concealed, 0, "{s:?}");
        assert!(s.from_redundancy >= 18, "{s:?}");
    }

    #[test]
    fn five_percent_random_loss_is_never_heard() {
        let mut x = 0x2545_F491u32;
        let lost: Vec<bool> = (0..1_000)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x % 100 < 5
            })
            .collect();
        let (s, _) = play(1_000, |f| lost[f as usize], 1.0, true);
        assert_eq!((s.concealed, s.underruns), (0, 0), "{s:?}");
    }

    #[test]
    fn a_longer_burst_is_resent() {
        // 40 ms with nothing arriving: redundancy brings back three
        // frames; the fourth is concealed at most, never a silent gap.
        let (s, _) = play(500, |f| (200..204).contains(&f), 1.0, true);
        assert!(s.concealed <= 1 && s.underruns == 0, "{s:?}");
        assert!(s.from_redundancy >= 3, "{s:?}");
        // Two such outages: one frame concealed each at most, never a gap,
        // and the buffer stays small enough for sync.
        let (s, _) = play(
            800,
            |f| (200..204).contains(&f) || (600..604).contains(&f),
            1.0,
            true,
        );
        assert!(s.concealed <= 2 && s.underruns == 0, "{s:?}");
        assert!(s.queued_ms <= 50, "{s:?}");
    }

    #[test]
    fn without_a_resend_a_long_gap_is_concealed_not_silent() {
        let (s, _) = play(500, |f| (200..210).contains(&f), 1.0, false);
        assert!(s.concealed >= 6, "{s:?}");
    }

    /// The biggest step between neighbouring samples of one channel,
    /// ignoring the silence before the device's first full read.
    fn worst_step(heard: &[f32]) -> f32 {
        let start = heard.iter().position(|v| v.abs() > 0.01).unwrap_or(0) / 2 * 2;
        heard[start..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| c[0])
            .collect::<Vec<_>>()
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0, f32::max)
    }

    #[test]
    fn no_clicks_while_following_drift() {
        // A 440 Hz tone at 0.5 moves at most 0.029 a sample; Opus adds a
        // little. A click (a gap, a dropped or repeated stretch) is far more.
        for rate in [1.0, 1.003, 0.997] {
            let (s, heard) = play(1_500, |_| false, rate, true);
            let w = worst_step(&heard);
            assert!(w < 0.06, "{rate}: step {w} {s:?}");
        }
    }

    /// m4b-test1: the Mac's output started after the sound did, and the
    /// sound stayed half a second behind for the whole session.
    #[test]
    fn a_late_output_doesnt_put_the_sound_behind() {
        let (s, _) = play_from(1_500, |_| false, 1.0, true, 500);
        assert!(s.latency_ms <= 45, "{s:?}");
        assert!(s.queued_ms <= 45, "{s:?}");
        assert_eq!((s.concealed, s.underruns), (0, 0), "{s:?}");
    }

    #[test]
    fn a_stall_is_caught_up_with_a_fade() {
        // The device stops for 300 ms (a busy Mac), then reads again.
        let mut s = AudioSender::new().unwrap();
        let mut r = AudioReceiver::new().unwrap();
        r.set_clock_offset(Some(0));
        let ring = r.ring();
        let mut pull = [0f32; FRAME_LEN / 2];
        let mut heard = Vec::new();
        for ms in 0..3_000u64 {
            let now = ms * 1_000;
            if ms % 10 == 0 {
                let d = s.frame(&tone((ms / 10) as u32), now + 1).unwrap().to_vec();
                r.push(&d, now);
            }
            r.tick(now, |_, _| {});
            let stalled = (1_000..1_300).contains(&ms);
            if ms > 40 && ms % 5 == 0 && !stalled {
                ring.read(&mut pull, 1.0);
                heard.extend_from_slice(&pull);
            }
        }
        let st = r.stats;
        assert!(st.skipped_ms >= 200, "{st:?}");
        // Back within a frame or two of the target after the jump, then
        // catching up the rest.
        assert!(st.latency_ms <= 60 && st.queued_ms <= 60, "{st:?}");
        // The jump is faded: no step bigger than the tone makes, except
        // where the stall cut it off (the device's own gap, not a click
        // this code made).
        let w = worst_step(&heard);
        assert!(w < 0.6, "step {w}");
    }

    /// m4b-test2: frames a few ms late (Wi-Fi jitter, a busy host) were
    /// concealed and then thrown away when they came.
    #[test]
    fn late_but_coming_is_waited_for() {
        let mut s = AudioSender::new().unwrap();
        let mut r = AudioReceiver::new().unwrap();
        let ring = r.ring();
        let mut pull = [0f32; FRAME_LEN / 2];
        let mut queue: Vec<(u64, Vec<u8>)> = Vec::new();
        for ms in 0..20_000u64 {
            let now = ms * 1_000;
            if ms % 10 == 0 {
                let f = (ms / 10) as u32;
                let d = s.frame(&tone(f), now + 1).unwrap().to_vec();
                // Every third frame 8 ms late, every 50th 14 ms late.
                let late = if f.is_multiple_of(50) {
                    14
                } else if f.is_multiple_of(3) {
                    8
                } else {
                    0
                };
                queue.push((ms + late, d));
            }
            queue.retain(|(t, d)| {
                if *t == ms {
                    r.push(d, now);
                    false
                } else {
                    true
                }
            });
            r.tick(now, |_, _| {});
            if ms > 40 && ms % 5 == 0 {
                ring.read(&mut pull, 1.0);
            }
        }
        let st = r.stats;
        assert_eq!((st.concealed, st.underruns), (0, 0), "{st:?}");
    }

    #[test]
    fn the_sound_waits_for_a_slower_picture() {
        let mut s = AudioSender::new().unwrap();
        let mut r = AudioReceiver::new().unwrap();
        r.set_clock_offset(Some(0));
        r.set_min_target(55_000);
        let ring = r.ring();
        let mut pull = [0f32; FRAME_LEN / 2];
        for ms in 0..5_000u64 {
            let now = ms * 1_000;
            if ms % 10 == 0 {
                let d = s.frame(&tone((ms / 10) as u32), now + 1).unwrap().to_vec();
                r.push(&d, now);
            }
            r.tick(now, |_, _| {});
            if ms > 40 && ms % 5 == 0 {
                ring.read(&mut pull, 1.0);
            }
        }
        let st = r.stats;
        assert!((50..=65).contains(&st.latency_ms), "{st:?}");
        assert_eq!((st.concealed, st.underruns), (0, 0), "{st:?}");
    }

    /// m5-test2: the hold went up, then the picture got quicker, and the
    /// sound stayed 34 ms late for minutes.
    #[test]
    fn the_sound_comes_back_when_the_picture_does() {
        let mut s = AudioSender::new().unwrap();
        let mut r = AudioReceiver::new().unwrap();
        r.set_clock_offset(Some(0));
        let ring = r.ring();
        let mut pull = [0f32; FRAME_LEN / 2];
        for ms in 0..8_000u64 {
            let now = ms * 1_000;
            r.set_min_target(if ms < 4_000 { 70_000 } else { 20_000 });
            if ms % 10 == 0 {
                let d = s.frame(&tone((ms / 10) as u32), now + 1).unwrap().to_vec();
                r.push(&d, now);
            }
            r.tick(now, |_, _| {});
            if ms > 40 && ms % 5 == 0 {
                ring.read(&mut pull, 1.0);
            }
            if ms == 3_999 {
                assert!(r.stats.latency_ms >= 60, "{:?}", r.stats);
            }
        }
        let st = r.stats;
        // 4 s after the hold came down: back near 20 ms, by playing
        // faster, with no gap.
        assert!(st.latency_ms <= 35, "{st:?}");
        assert_eq!((st.concealed, st.underruns), (0, 0), "{st:?}");
    }

    #[test]
    fn clock_drift_is_followed_without_gaps() {
        // The viewer's device runs 0.3 % fast, then 0.3 % slow.
        for rate in [1.003, 0.997] {
            let (s, _) = play(3_000, |_| false, rate, true);
            assert_eq!((s.concealed, s.underruns), (0, 0), "{rate} {s:?}");
            assert!((15..=45).contains(&s.depth_ms), "{rate} {s:?}");
            // And the sound never drifts behind the picture.
            assert!(s.queued_ms <= 50 && s.latency_ms <= 50, "{rate} {s:?}");
        }
    }

    #[test]
    fn auto_buffer_steadier_after_close_gaps_and_back_after_calm() {
        let mut r = AudioReceiver::new().unwrap();
        r.set_buffer(BUFFER_AUTO);
        assert!(!r.steady);
        r.gap(1_000_000);
        assert!(!r.steady, "one gap alone keeps the lowest delay");
        r.gap(90_000_000);
        assert!(!r.steady, "89 s apart: not close together");
        r.gap(100_000_000);
        assert!(r.steady, "10 s apart: the steadier buffer");
        assert_eq!(r.stats.auto_switches, 1);
        // Calm for over 2 min: a tick goes back to the lowest delay.
        r.next = Some(0);
        r.tick(100_000_000 + AUTO_LOWEST_AFTER_US + 1, |_, _| {});
        assert!(!r.steady);
        assert_eq!(r.stats.auto_switches, 2);
        assert!(describe(&AudioStats {
            frames: 1,
            ..r.stats
        })
        .contains("automatic: lowest delay now, switched 2 times"));
        // The settings still work as before.
        r.set_buffer(BUFFER_STEADY);
        assert!(r.steady && !r.stats.auto);
        r.set_buffer(BUFFER_LOWEST);
        assert!(!r.steady);
    }
}
