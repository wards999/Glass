//! The scorecard (ADR 0033): a fixed test scene the host streams instead of
//! its screen, and the viewer's scoring of it against SPEC §0's targets.
//! Same content and timing every run, so builds compare by numbers.
//!
//! Timeline (scene time, from when the host made the scene):
//! - warm-up: card 0 and a barcode of the scene's age in ms (a new frame
//!   every refresh), from which the viewer finds scene time 0 on its own
//!   clock (input packets can't start it: heartbeats send them anyway);
//! - [`CARDS`] changes of a text-heavy grey test card, each
//!   held [`CARD_US`]: how long until the viewer's picture matches it to
//!   [`SHARP_DB`] (target: [`SHARP_TARGET_US`]);
//! - [`MOTION_US`] of the card scrolling [`SCROLL_PX`] a frame, one frame per
//!   viewer refresh: refreshes without a new picture, interval spread;
//! - [`VIDEO_US`] of a video: the card panning at 30 fps, every
//!   [`VIDEO_HOLD_EVERY`]th frame late (shown twice, as a browser does now
//!   and then): frames shown off their beat, and the host's encode times
//!   (m5-test139: a YouTube video on QUIETPC stuttered);
//! - [`LATENCY_US`] of a still card with a marker that changes with every
//!   input: the viewer presses or lets go of F24 every [`INPUT_EVERY_US`]
//!   (an event, which a host counts as input that changes the picture; a
//!   pointer move alone doesn't) and times input -> screen.
//!
//! The card is grey (R = G = B), so its Y is the same in BT.601 and BT.709
//! and the viewer can compare decoded luma with the original exactly.

use crate::clipboard::{ClipLink, FetchState};
use crate::stats::StatRing;
use std::path::PathBuf;
use std::sync::{Arc, Weak};

pub const WARMUP_US: u64 = 3_500_000;
/// The barcode (warm-up only): 16 bits of the scene's age in ms, one
/// `BAR_CELL` square each, black = 1, top left; a second row holds the
/// value inverted, and a reading counts only if the rows agree (m5-test37:
/// a blurry 4:4:4 warm-up misread).
pub const BAR_BITS: u32 = 16;
pub const BAR_CELL: u32 = 16;
pub const CARDS: usize = 6;
pub const CARD_US: u64 = 2_000_000;
pub const MOTION_START_US: u64 = WARMUP_US + CARDS as u64 * CARD_US;
pub const MOTION_US: u64 = 10_000_000;
pub const VIDEO_START_US: u64 = MOTION_START_US + MOTION_US;
pub const VIDEO_US: u64 = 10_000_000;
/// The video's frame time (30 fps), every this many slots one held over.
pub const VIDEO_FRAME_US: u64 = 33_333;
pub const VIDEO_HOLD_EVERY: u64 = 15;
/// Rows the card pans per video frame.
pub const VIDEO_PAN_PX: u32 = 12;
/// A video frame shown this far off its beat is a stutter (µs).
pub const VIDEO_LATE_US: u64 = 25_000;
pub const LATENCY_START_US: u64 = VIDEO_START_US + VIDEO_US;
pub const LATENCY_US: u64 = 10_000_000;
pub const END_US: u64 = LATENCY_START_US + LATENCY_US;
/// The file part starts halfway through the delay part (m5-test136): the
/// second half's delay is measured while a copy is going ("delay while
/// copying"; a 1.75 GB copy to QUIETPC went at 4.7 MB/s and the scorecard
/// never saw a copy and the picture together).
const COPY_START_US: u64 = LATENCY_START_US + LATENCY_US / 2;
/// Rows the card moves per frame while scrolling.
pub const SCROLL_PX: u32 = 3;
/// "Visually lossless" (SPEC §0).
pub const SHARP_DB: f64 = 45.0;
pub const SHARP_TARGET_US: u64 = 150_000;
pub const INPUT_EVERY_US: u64 = 100_000;
/// The marker square (top left) that answers input in the delay part.
pub const MARKER: u32 = 64;
/// F24's HID usage: the delay part's key.
pub const DELAY_KEY: u8 = 0x73;
/// The file part (after the delay part): this many MB each way through
/// the clipboard's file path, as a copy and paste would go.
pub const FILE_MB: u32 = 100;
/// Proposed target (each way, MB/s); SPEC section 0 to confirm.
pub const FILE_TARGET_MBPS: f64 = 30.0;
/// A file transfer that takes longer than this has failed.
const FILE_TIMEOUT_US: u64 = 120_000_000;

/// A fresh folder in the system's temp folder for one side of the file part.
fn file_dir(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "glass-scorecard-{tag}-{}-{}",
        std::process::id(),
        crate::clock::now_us()
    ))
}

/// A test file of `mb` MB (bytes that don't compress) in a new folder.
fn write_test_file(dir: &std::path::Path, mb: u32) -> std::io::Result<PathBuf> {
    use std::io::Write;
    std::fs::create_dir_all(dir)?;
    let path = dir.join(format!("glass-scorecard-{mb}MB.bin"));
    let mut f = std::io::BufWriter::new(std::fs::File::create(&path)?);
    let mut block = vec![0u8; 1 << 20];
    let mut z = 0x2545_F491_4F6C_DD1Du64;
    for _ in 0..mb {
        for c in block.chunks_mut(8) {
            z = splitmix(z);
            c.copy_from_slice(&z.to_le_bytes()[..c.len()]);
        }
        f.write_all(&block)?;
    }
    f.flush()?;
    Ok(path)
}

/// Host: the viewer asked for the file part's download: make the file,
/// offer it as a copy would, and remove it once it's gone (or in 3 min).
pub fn host_send_test_file(clip: Arc<ClipLink>, mb: u32) {
    let _ = std::thread::Builder::new()
        .name("glass-scorecard-file".into())
        .spawn(move || {
            let dir = file_dir("out");
            if let Ok(path) = write_test_file(&dir, mb.clamp(1, 1024)) {
                clip.send_files(vec![path]);
                let until = crate::clock::now_us() + 180_000_000;
                std::thread::sleep(std::time::Duration::from_millis(500));
                while crate::clock::now_us() < until {
                    let p = clip.progress();
                    if p.out_total > 0 && p.out_done >= p.out_total {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }
            let _ = std::fs::remove_dir_all(&dir);
        });
}

/// Host, in a scorecard session: take whatever files the viewer offers
/// (the file part's upload), as a paste would, then delete them. Ends with
/// the session (or after 15 minutes).
pub fn host_take_test_files(clip: Weak<ClipLink>) {
    let _ = std::thread::Builder::new()
        .name("glass-scorecard-take".into())
        .spawn(move || {
            let until = crate::clock::now_us() + 900_000_000;
            // Set before any offer: one of files is only taken with a folder.
            let dir = file_dir("in");
            if let Some(c) = clip.upgrade() {
                c.set_file_dir(Some(dir.clone()));
            }
            while crate::clock::now_us() < until {
                let Some(c) = clip.upgrade() else { break };
                if let Some(o) = c.take_offer() {
                    let _ = c.fetch_wait(o.id, std::time::Duration::from_secs(180));
                    let _ = std::fs::remove_dir_all(&dir);
                }
                drop(c);
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            let _ = std::fs::remove_dir_all(&dir);
        });
}

/// The viewer's side of the file part.
enum FileStep {
    /// Not yet (the scene isn't over).
    Waiting,
    /// Asked the host for its file at this time (it lands in `dir`: an
    /// offer of files is only taken with a folder set); waiting for it.
    Asked {
        at: u64,
        dir: PathBuf,
    },
    /// Fetching offer `id` into `dir` since `from`.
    Down {
        id: u32,
        from: u64,
        dir: PathBuf,
    },
    /// Offered our file (in `dir`) since `from`; the host takes it.
    Up {
        from: u64,
        dir: PathBuf,
    },
    Done,
}

/// Barcode readings: the start time is the median of the latest `RECENT`;
/// until `SETTLED` came, every decoded picture is looked at.
const RECENT: usize = 60;
const SETTLED: usize = 30;
/// Motion and delay samples skip this much at the start of their part.
const SETTLE_US: u64 = 500_000;

/// What the scene shows at scene time `t_us`, for a viewer at `fps`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Card 0 during warm-up, then cards 1..=CARDS.
    Still {
        card: usize,
    },
    /// The `frame`th frame of the scroll.
    Motion {
        frame: u64,
    },
    /// The video: the `frame`th picture (held ones repeat the one before).
    Video {
        frame: u64,
    },
    Latency,
    Done,
}

pub fn phase_at(t_us: u64, fps: u32) -> Phase {
    if t_us < WARMUP_US {
        Phase::Still { card: 0 }
    } else if t_us < MOTION_START_US {
        Phase::Still {
            card: 1 + ((t_us - WARMUP_US) / CARD_US) as usize,
        }
    } else if t_us < VIDEO_START_US {
        Phase::Motion {
            frame: (t_us - MOTION_START_US) * fps.max(1) as u64 / 1_000_000,
        }
    } else if t_us < LATENCY_START_US {
        let n = video_slot(t_us);
        Phase::Video {
            frame: n - (n + 1) / VIDEO_HOLD_EVERY,
        }
    } else if t_us < END_US {
        Phase::Latency
    } else {
        Phase::Done
    }
}

/// The video's slot at scene time `t_us` (within the video part).
fn video_slot(t_us: u64) -> u64 {
    t_us.saturating_sub(VIDEO_START_US) / VIDEO_FRAME_US
}

/// Scene time of the next change after `t_us` (when a host showing it
/// needs a new frame without input), or `None` when it's over.
pub fn next_change_us(t_us: u64, fps: u32) -> Option<u64> {
    let frame_us = 1_000_000 / fps.max(1) as u64;
    match phase_at(t_us, fps) {
        // The barcode changes every frame.
        Phase::Still { card: 0 } => Some((t_us + frame_us).min(WARMUP_US)),
        Phase::Still { card } => Some(WARMUP_US + card as u64 * CARD_US),
        Phase::Motion { frame } => {
            let next = MOTION_START_US + (frame + 1) * 1_000_000 / fps.max(1) as u64;
            Some(next.min(VIDEO_START_US))
        }
        // The next slot (a held one draws nothing new).
        Phase::Video { .. } => {
            let next = VIDEO_START_US + (video_slot(t_us) + 1) * VIDEO_FRAME_US;
            Some(next.min(LATENCY_START_US))
        }
        Phase::Latency => Some(END_US),
        Phase::Done => None,
    }
}

fn splitmix(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

const INK: u8 = 24;
const PAPER: u8 = 232;

/// Limited-range (video) Y of grey level `v`.
fn video_y(v: u8) -> u8 {
    (16 + (v as u32 * 219 + 127) / 255) as u8
}

/// The test card: `height` rows that repeat (the scroll wraps), grey.
pub struct Scene {
    pub width: u32,
    pub height: u32,
    gray: Vec<u8>,
    y_of: [u8; 256],
}

impl Scene {
    pub fn new(width: u32, height: u32) -> Self {
        let (w, h) = (width.max(16) as usize, height.max(16) as usize);
        let mut gray = vec![PAPER; w * h];
        for y in 0..h {
            let row = &mut gray[y * w..(y + 1) * w];
            for (x, px) in row.iter_mut().enumerate() {
                *px = Self::pixel(x, y, w, h);
            }
        }
        let mut y_of = [0u8; 256];
        for (v, out) in y_of.iter_mut().enumerate() {
            *out = video_y(v as u8);
        }
        Self {
            width: w as u32,
            height: h as u32,
            gray,
            y_of,
        }
    }

    /// Three quarters small text (6x12 cells, 1-pixel strokes), then fine
    /// line patterns, then a photo-like gradient with grain.
    fn pixel(x: usize, y: usize, w: usize, h: usize) -> u8 {
        let band = x * 8 / w;
        if band < 6 {
            let (cx, cy, gx, gy) = (x / 6, y / 12, x % 6, y % 12);
            if gx == 5 || gy >= 9 {
                return PAPER;
            }
            let cell = splitmix((cx as u64) << 32 | cy as u64);
            // Word gaps, and every 18th line a blank one (paragraphs).
            if cell.is_multiple_of(7) || cy % 18 == 17 {
                return PAPER;
            }
            let bit = gy * 5 + gx;
            let ink = (cell >> bit) & 1 == 1 && (splitmix(cell) >> bit) & 1 == 1;
            if ink {
                INK
            } else {
                PAPER
            }
        } else if band == 6 {
            let q = y * 4 / h;
            let on = match q {
                0 => (x + y).is_multiple_of(2),
                1 => x.is_multiple_of(2),
                2 => y.is_multiple_of(2),
                _ => (x + y) % 4 < 2,
            };
            if on {
                INK
            } else {
                PAPER
            }
        } else {
            let base = 40 + ((x * 3 + y * 2) % 512) as i32 * 170 / 512;
            let grain = (splitmix((x as u64) << 32 | y as u64) % 41) as i32 - 20;
            (base + grain).clamp(0, 255) as u8
        }
    }

    /// The card's offset (rows) for a phase: each still card is a different
    /// part of it, the scroll moves through it.
    pub fn offset(&self, phase: Phase) -> u32 {
        match phase {
            Phase::Still { card } => (card as u32 * 389 + (card * card) as u32 * 61) % self.height,
            Phase::Motion { frame } => {
                ((frame % self.height as u64) as u32 * SCROLL_PX) % self.height
            }
            Phase::Video { frame } => {
                ((frame % self.height as u64) as u32 * VIDEO_PAN_PX) % self.height
            }
            Phase::Latency | Phase::Done => 0,
        }
    }

    /// Grey row `y` of the picture at `offset`.
    pub fn row(&self, offset: u32, y: u32) -> &[u8] {
        let w = self.width as usize;
        let r = ((y + offset) % self.height) as usize;
        &self.gray[r * w..(r + 1) * w]
    }

    /// The card twice over as BGRA (`2 * height` rows, `4 * width` bytes
    /// each): a host copies `height` rows from any offset with one GPU copy.
    pub fn tall_bgra(&self) -> Vec<u8> {
        let w = self.width as usize;
        let mut out = Vec::with_capacity(w * 4 * self.height as usize * 2);
        for _ in 0..2 {
            for y in 0..self.height {
                for &v in self.row(0, y) {
                    out.extend_from_slice(&[v, v, v, 255]);
                }
            }
        }
        out
    }

    /// The barcode's grey squares for `age_ms` (BAR_BITS squares of
    /// BAR_CELL pixels in a row, bit 0 leftmost; below them the inverse):
    /// `BAR_BITS * BAR_CELL` wide, `2 * BAR_CELL` tall.
    pub fn barcode_gray(age_ms: u16) -> Vec<u8> {
        let (w, c) = ((BAR_BITS * BAR_CELL) as usize, BAR_CELL as usize);
        let mut out = vec![PAPER; w * c * 2];
        for y in 0..c * 2 {
            let v = if y < c { age_ms } else { !age_ms };
            for x in 0..w {
                if (v >> (x / c)) & 1 == 1 {
                    out[y * w + x] = INK;
                }
            }
        }
        out
    }

    /// Reads the barcode from decoded limited-range luma, if it's there
    /// (every square clearly dark or light).
    pub fn read_barcode(y_plane: &[u8], stride: usize) -> Option<u16> {
        let c = BAR_CELL as usize;
        let (ink, paper) = (video_y(INK) as u32, video_y(PAPER) as u32);
        let row = |top: usize| -> Option<u16> {
            let mut v = 0u16;
            for bit in 0..BAR_BITS as usize {
                let mut sum = 0u32;
                for y in top + c / 4..top + c * 3 / 4 {
                    for x in bit * c + c / 4..bit * c + c * 3 / 4 {
                        sum += *y_plane.get(y * stride + x)? as u32;
                    }
                }
                let mean = sum / ((c / 2) * (c / 2)) as u32;
                if mean < ink + 30 {
                    v |= 1 << bit;
                } else if mean <= paper - 30 {
                    return None;
                }
            }
            Some(v)
        };
        let v = row(0)?;
        (row(c)? == !v).then_some(v)
    }

    /// What a host shows at scene time `t_us` for a viewer at `fps`:
    /// (offset, marker, barcode), or `None` once the scene is over. A host
    /// draws a frame whenever this changes; `marker` is its input parity.
    pub fn content(
        &self,
        t_us: u64,
        fps: u32,
        marker: bool,
    ) -> Option<(u32, Option<bool>, Option<u16>)> {
        let phase = phase_at(t_us, fps);
        if phase == Phase::Done {
            return None;
        }
        Some((
            self.offset(phase),
            (phase == Phase::Latency).then_some(marker),
            (phase == Phase::Still { card: 0 })
                .then_some((t_us / 1000).min(u16::MAX as u64) as u16),
        ))
    }

    /// The marker's grey for the input count's parity.
    pub fn marker_gray(odd: bool) -> u8 {
        if odd {
            INK
        } else {
            PAPER
        }
    }

    /// Limited-range luma of the picture at `offset` (with the marker if
    /// `marker` is set), into `out` rows of `stride` bytes: for hosts whose
    /// encoder takes YCbCr (the Mac).
    pub fn fill_video_y(
        &self,
        offset: u32,
        marker: Option<bool>,
        barcode: Option<u16>,
        out: &mut [u8],
        stride: usize,
    ) {
        let w = self.width as usize;
        let bar = barcode.map(Self::barcode_gray);
        let bw = (BAR_BITS * BAR_CELL) as usize;
        for y in 0..self.height {
            let dst = &mut out[y as usize * stride..y as usize * stride + w];
            for (d, &v) in dst.iter_mut().zip(self.row(offset, y)) {
                *d = self.y_of[v as usize];
            }
            if let Some(odd) = marker {
                if y < MARKER {
                    let m = self.y_of[Self::marker_gray(odd) as usize];
                    dst[..MARKER as usize].fill(m);
                }
            }
            if let Some(bar) = &bar {
                if y < 2 * BAR_CELL && bw <= w {
                    let src = &bar[y as usize * bw..(y as usize + 1) * bw];
                    for (d, &v) in dst[..bw].iter_mut().zip(src) {
                        *d = self.y_of[v as usize];
                    }
                }
            }
        }
    }

    /// PSNR (dB) of decoded limited-range luma (`stride` bytes a row) against
    /// the picture at `offset`; 99 if identical.
    pub fn psnr_y(&self, offset: u32, y_plane: &[u8], stride: usize) -> f64 {
        let w = self.width as usize;
        let mut sum: u64 = 0;
        for y in 0..self.height {
            let got = &y_plane[y as usize * stride..y as usize * stride + w];
            for (&g, &v) in got.iter().zip(self.row(offset, y)) {
                let d = g as i32 - self.y_of[v as usize] as i32;
                sum += (d * d) as u64;
            }
        }
        if sum == 0 {
            return 99.0;
        }
        let mse = sum as f64 / (w * self.height as usize) as f64;
        10.0 * (255.0f64 * 255.0 / mse).log10()
    }
}

/// One still card's result.
#[derive(Debug, Clone, Copy, Default)]
struct Card {
    /// Capture time (viewer clock) of its first frame.
    change_us: u64,
    first_db: f64,
    best_db: f64,
    sharp_after_us: Option<u64>,
    /// The frame that made it sharp: its encode + network time (the part
    /// the hardware sets; the wait before it is Glass's choice).
    sharp_hw_us: Option<u64>,
    /// When the host made that frame, after the change (its wait).
    sharp_made_us: Option<u64>,
}

/// PASS, FAIL, or LIMIT: missed because a piece of hardware is at its
/// maximum (named), not because of Glass (SPEC section 0, "Good enough").
fn verdict(pass: bool, limit: Option<String>) -> String {
    match (pass, limit) {
        (true, _) => "PASS".into(),
        (false, Some(why)) => format!("LIMIT ({why})"),
        (false, None) => "FAIL".into(),
    }
}

/// The viewer's side: fed decoded pictures and presents, scores at the end.
pub struct Scorecard {
    pub scene: Scene,
    fps: u32,
    /// Scene time 0 on the viewer's clock: the median of capture time minus
    /// the barcode's age over the warm-up's frames (robust to a stray one).
    t0: Option<u64>,
    starts: Vec<u64>,
    cards: [Card; CARDS + 1],
    /// Capture time -> luma PSNR of decoded still pictures (a few dozen).
    psnr: Vec<(u64, f64)>,
    /// Scrolling: (capture, shown) of each picture shown, and (capture,
    /// encode, network) of each received (m5-test170: what made a late
    /// one late).
    motion_shown: Vec<(u64, u64)>,
    motion_frames: Vec<(u64, u32, u32)>,
    latency: StatRing,
    /// The video: (slot, shown) of each picture shown, and the host's
    /// encode times.
    video_shown: Vec<(u64, u64)>,
    video_enc: StatRing,
    video_delay: StatRing,
    /// Delay answers while a copy was going (the delay part's second half).
    latency_copy: StatRing,
    /// Each part's host encode and network times (µs), for LIMIT.
    motion_enc: StatRing,
    motion_net: StatRing,
    delay_enc: StatRing,
    delay_net: StatRing,
    /// Still frames: (capture, encode + network) (a few hundred).
    still_hw: Vec<(u64, u64)>,
    next_input_us: u64,
    flip: bool,
    file: FileStep,
    down_us: Option<u64>,
    up_us: Option<u64>,
    file_error: Option<&'static str>,
}

impl Scorecard {
    pub fn new(width: u32, height: u32, fps: u32) -> Self {
        Self {
            scene: Scene::new(width, height),
            fps: fps.max(1),
            t0: None,
            starts: Vec::with_capacity(1024),
            cards: [Card::default(); CARDS + 1],
            psnr: Vec::with_capacity(256),
            motion_shown: Vec::with_capacity(4096),
            motion_frames: Vec::with_capacity(4096),
            latency: StatRing::new(),
            video_shown: Vec::with_capacity(512),
            video_enc: StatRing::new(),
            video_delay: StatRing::new(),
            latency_copy: StatRing::new(),
            motion_enc: StatRing::new(),
            motion_net: StatRing::new(),
            delay_enc: StatRing::new(),
            delay_net: StatRing::new(),
            still_hw: Vec::with_capacity(1024),
            next_input_us: 0,
            flip: false,
            file: FileStep::Waiting,
            down_us: None,
            up_us: None,
            file_error: None,
        }
    }

    pub fn is_started(&self) -> bool {
        self.t0.is_some()
    }

    /// Scene time of a frame captured at `capture_us` (viewer clock).
    pub fn scene_time(&self, capture_us: u64) -> Option<u64> {
        self.t0
            .filter(|&t0| capture_us >= t0)
            .map(|t0| capture_us - t0)
    }

    /// Whether to look at this decoded picture: the warm-up (its barcode)
    /// and the still cards.
    pub fn wants_picture(&self, capture_us: u64) -> bool {
        // Until enough barcode readings agree, every picture: a start time
        // from one early reading (the clock sync not settled yet) put the
        // rest of the warm-up past it, and it was never read again
        // (m5-test40, QUIETPC 4:2:0: every card at 10.8 dB).
        self.starts.len() < SETTLED
            || matches!(
                self.scene_time(capture_us).map(|t| phase_at(t, self.fps)),
                None | Some(Phase::Still { .. })
            )
    }

    /// A decoded picture's luma (one `wants_picture` asked for).
    pub fn picture(&mut self, capture_us: u64, y_plane: &[u8], stride: usize) {
        if capture_us == 0 {
            return;
        }
        // The barcode is only in the warm-up, and the inverted row makes a
        // false reading all but impossible: every reading counts, the latest
        // ones most (the clock sync settles over the first moments).
        if let Some(age) = Scene::read_barcode(y_plane, stride) {
            if self.starts.len() == 1024 {
                self.starts.remove(0);
            }
            self.starts
                .push(capture_us.saturating_sub(age as u64 * 1000));
            let recent = &self.starts[self.starts.len().saturating_sub(RECENT)..];
            let mut s = recent.to_vec();
            s.sort_unstable();
            self.t0 = Some(s[s.len() / 2]);
            return;
        }
        let Some(t) = self.scene_time(capture_us) else {
            return;
        };
        let Phase::Still { card } = phase_at(t, self.fps) else {
            return;
        };
        let db = self
            .scene
            .psnr_y(self.scene.offset(Phase::Still { card }), y_plane, stride);
        let c = &mut self.cards[card];
        if c.change_us == 0 {
            c.change_us = capture_us;
            c.first_db = db;
        }
        c.best_db = c.best_db.max(db);
        if self.psnr.len() < 1024 {
            self.psnr.push((capture_us, db));
        }
    }

    /// A received frame's host encode time and its time on the network
    /// (capture + encode to its last packet), both µs.
    pub fn frame_times(&mut self, capture_us: u64, encode_us: u32, network_us: u32) {
        let Some(t) = self.scene_time(capture_us) else {
            return;
        };
        match phase_at(t, self.fps) {
            Phase::Motion { .. } => {
                self.motion_enc.push(encode_us);
                self.motion_net.push(network_us);
                if self.motion_frames.len() < 4096 {
                    self.motion_frames.push((capture_us, encode_us, network_us));
                }
            }
            Phase::Video { .. } => self.video_enc.push(encode_us),
            Phase::Latency if t < COPY_START_US => {
                self.delay_enc.push(encode_us);
                self.delay_net.push(network_us);
            }
            Phase::Still { card } if card > 0 && self.still_hw.len() < 4096 => {
                self.still_hw
                    .push((capture_us, encode_us as u64 + network_us as u64));
            }
            _ => {}
        }
    }

    /// Scrolling's late pictures by what made them late (m5-test170): the
    /// host captured nothing for longer than the beat (its encoder busy with
    /// the frame before, or nothing captured), or, against the picture
    /// before, the most added by the host's encode, the network, or this
    /// viewer (waiting, decode and display).
    fn late_causes(&self, beat: f64) -> String {
        let times: std::collections::HashMap<u64, (u32, u32)> = self
            .motion_frames
            .iter()
            .map(|&(c, e, n)| (c, (e, n)))
            .collect();
        let (mut host_gap, mut host_slow, mut enc, mut net, mut viewer, mut unknown) =
            (0u32, 0u32, 0u32, 0u32, 0u32, 0u32);
        for w in self.motion_shown.windows(2) {
            let ((c0, s0), (c1, s1)) = (w[0], w[1]);
            if (s1.saturating_sub(s0) as f64) < beat * 1.5 {
                continue;
            }
            let (Some(&(e0, n0)), Some(&(e1, n1))) = (times.get(&c0), times.get(&c1)) else {
                unknown += 1;
                continue;
            };
            if (c1.saturating_sub(c0) as f64) >= beat * 1.5 {
                // The host made no picture in time.
                if e0 as f64 > beat {
                    host_slow += 1;
                } else {
                    host_gap += 1;
                }
                continue;
            }
            let d_enc = e1 as i64 - e0 as i64;
            let d_net = n1 as i64 - n0 as i64;
            let rest0 = s0 as i64 - c0 as i64 - e0 as i64 - n0 as i64;
            let rest1 = s1 as i64 - c1 as i64 - e1 as i64 - n1 as i64;
            let d_view = rest1 - rest0;
            if d_net >= d_enc && d_net >= d_view {
                net += 1;
            } else if d_enc >= d_view {
                enc += 1;
            } else {
                viewer += 1;
            }
        }
        format!(
            "  late scrolling pictures by cause: the host captured none in time {host_gap}, the host's encoder still busy {host_slow}, a slow encode {enc}, the network {net}, this viewer (waiting, decode, display) {viewer}{}\n",
            if unknown > 0 { format!(", not known {unknown}") } else { String::new() }
        )
    }

    /// A present of the frame captured at `capture_us` reached the screen
    /// at `shown_us`; `input_us`: when its input was sent, if it answered one.
    pub fn presented(&mut self, capture_us: u64, shown_us: u64, input_us: Option<u64>) {
        let Some(t) = self.scene_time(capture_us) else {
            return;
        };
        match phase_at(t, self.fps) {
            Phase::Still { card } if card > 0 => {
                let db = self
                    .psnr
                    .iter()
                    .find(|p| p.0 == capture_us)
                    .map(|p| p.1)
                    .unwrap_or(0.0);
                let hw = self
                    .still_hw
                    .iter()
                    .find(|f| f.0 == capture_us)
                    .map(|f| f.1);
                let c = &mut self.cards[card];
                if c.sharp_after_us.is_none() && c.change_us > 0 && db >= SHARP_DB {
                    c.sharp_after_us = Some(shown_us.saturating_sub(c.change_us));
                    c.sharp_hw_us = hw;
                    c.sharp_made_us = Some(capture_us.saturating_sub(c.change_us));
                }
            }
            Phase::Motion { .. } if t >= MOTION_START_US + SETTLE_US => {
                if self.motion_shown.len() < 4096 {
                    self.motion_shown.push((capture_us, shown_us))
                }
            }
            Phase::Video { .. } if t >= VIDEO_START_US + SETTLE_US => {
                // The nearest slot: a picture is drawn at its slot's start,
                // and this side's idea of scene time is a ms or two off.
                let slot = (t - VIDEO_START_US + VIDEO_FRAME_US / 2) / VIDEO_FRAME_US;
                if self.video_shown.last().is_none_or(|l| l.0 != slot)
                    && self.video_shown.len() < 4096
                {
                    self.video_shown.push((slot, shown_us));
                    self.video_delay
                        .push(shown_us.saturating_sub(capture_us).min(u32::MAX as u64) as u32);
                }
            }
            Phase::Latency if t >= LATENCY_START_US + SETTLE_US => {
                if let Some(sent) = input_us {
                    let d = shown_us.saturating_sub(sent).min(u32::MAX as u64) as u32;
                    if t < COPY_START_US {
                        self.latency.push(d);
                    } else if matches!(self.file, FileStep::Down { .. } | FileStep::Up { .. }) {
                        self.latency_copy.push(d);
                    }
                }
            }
            _ => {}
        }
    }

    /// Viewer clock now: whether to press (`true`) or let go of F24 (the
    /// delay part); nothing on either OS answers it.
    pub fn input_due(&mut self, now_us: u64) -> Option<bool> {
        let t0 = self.t0?;
        let t = now_us.checked_sub(t0)?;
        if !(LATENCY_START_US + 200_000..END_US - 200_000).contains(&t)
            || now_us < self.next_input_us
        {
            return None;
        }
        self.next_input_us = now_us + INPUT_EVERY_US;
        self.flip = !self.flip;
        Some(self.flip)
    }

    /// The file part, from halfway through the delay part: `FILE_MB` down (asked of
    /// the host with `ask`, which sends `Tune { TUNE_FILE_TEST_MB, MB }`),
    /// then up, each timed through the session's own clipboard link. Call
    /// often (it doesn't block, except to write the upload's file).
    pub fn step_files(&mut self, clip: &Arc<ClipLink>, now_us: u64, ask: &dyn Fn(u32)) {
        let Some(t0) = self.t0 else { return };
        let up = |s: &mut Self| match write_test_file(&file_dir("up"), FILE_MB) {
            Ok(path) => {
                let dir = path.parent().map(PathBuf::from).unwrap_or_default();
                clip.send_files(vec![path]);
                s.file = FileStep::Up { from: now_us, dir };
            }
            Err(_) => {
                s.file_error
                    .get_or_insert("couldn't write the upload's test file");
                s.file = FileStep::Done;
            }
        };
        match std::mem::replace(&mut self.file, FileStep::Done) {
            FileStep::Waiting if now_us >= t0 + COPY_START_US => {
                let dir = file_dir("down");
                clip.set_file_dir(Some(dir.clone()));
                ask(FILE_MB);
                self.file = FileStep::Asked { at: now_us, dir };
            }
            FileStep::Asked { at, dir } => {
                if let Some(o) = clip.take_offer() {
                    clip.fetch(o.id);
                    self.file = FileStep::Down {
                        id: o.id,
                        from: now_us,
                        dir,
                    };
                } else if now_us.saturating_sub(at) > 30_000_000 {
                    self.file_error = Some("the host didn't offer its test file");
                    up(self);
                } else {
                    self.file = FileStep::Asked { at, dir };
                }
            }
            FileStep::Down { id, from, dir } => match clip.fetch(id) {
                FetchState::Done(_) => {
                    self.down_us = Some(now_us - from);
                    let _ = std::fs::remove_dir_all(&dir);
                    up(self);
                }
                FetchState::Pending if now_us - from < FILE_TIMEOUT_US => {
                    self.file = FileStep::Down { id, from, dir }
                }
                _ => {
                    self.file_error
                        .get_or_insert("the download failed or took over 2 minutes");
                    let _ = std::fs::remove_dir_all(&dir);
                    up(self);
                }
            },
            FileStep::Up { from, dir } => {
                let p = clip.progress();
                if p.out_total > 0 && p.out_done >= p.out_total {
                    self.up_us = Some(now_us - from);
                    let _ = std::fs::remove_dir_all(&dir);
                } else if now_us - from < FILE_TIMEOUT_US {
                    self.file = FileStep::Up { from, dir };
                } else {
                    self.file_error
                        .get_or_insert("the upload took over 2 minutes");
                    let _ = std::fs::remove_dir_all(&dir);
                }
            }
            other => self.file = other,
        }
    }

    /// The scene and the file part are over (viewer clock now).
    pub fn finished(&self, now_us: u64) -> bool {
        self.t0.is_some_and(|t0| now_us >= t0 + END_US + 1_000_000)
            && matches!(self.file, FileStep::Done)
    }

    /// The scorecard: one line per target, PASS, FAIL, or LIMIT (missed
    /// because of the hardware, which it names).
    pub fn report(&self, what: &str) -> String {
        let mut out = format!(
            "scorecard (ADR 0033): {what} | test scene {}x{} @ {} Hz | targets: SPEC section 0\n",
            self.scene.width, self.scene.height, self.fps
        );
        if self.t0.is_none() {
            out.push_str("  not run: no test scene recognised (the host may be on another Glass build: both ends need the same one)\n");
            return out;
        }
        // Sharpness.
        let cards: Vec<&Card> = self.cards[1..].iter().filter(|c| c.change_us > 0).collect();
        let mut sharp: Vec<u64> = cards.iter().filter_map(|c| c.sharp_after_us).collect();
        sharp.sort_unstable();
        let never = cards.len() - sharp.len();
        let worst_best = cards
            .iter()
            .map(|c| c.best_db)
            .fold(f64::INFINITY, f64::min);
        let mut first: Vec<f64> = cards.iter().map(|c| c.first_db).collect();
        first.sort_by(|a, b| a.total_cmp(b));
        let pass = !cards.is_empty() && never == 0 && sharp.iter().all(|&s| s <= SHARP_TARGET_US);
        // LIMIT only if, on every late change, encoding and sending the
        // sharp frame alone took longer than the target (the wait before
        // it is Glass's own choice); a change that never got sharp is FAIL.
        let late: Vec<&&Card> = cards
            .iter()
            .filter(|c| c.sharp_after_us.is_none_or(|s| s > SHARP_TARGET_US))
            .collect();
        let limit = (!late.is_empty()
            && late
                .iter()
                .all(|c| c.sharp_hw_us.is_some_and(|h| h > SHARP_TARGET_US)))
        .then(|| {
            let worst = late.iter().filter_map(|c| c.sharp_hw_us).max().unwrap_or(0);
            format!(
                "encoding and sending the sharp frame alone took up to {:.0} ms",
                worst as f64 / 1e3
            )
        });
        out.push_str(&format!(
            "  sharpness: {} of {} changes reached {:.0} dB{} | first frame p50 {:.1} dB, best of the worst {:.1} dB (target: {:.0} dB within {} ms) {}\n",
            sharp.len(),
            cards.len(),
            SHARP_DB,
            if sharp.is_empty() {
                String::new()
            } else {
                format!(
                    ", after p50 {:.0} ms, worst {:.0} ms",
                    sharp[sharp.len() / 2] as f64 / 1e3,
                    sharp[sharp.len() - 1] as f64 / 1e3
                )
            },
            first.get(first.len() / 2).copied().unwrap_or(0.0),
            if worst_best.is_finite() { worst_best } else { 0.0 },
            SHARP_DB,
            SHARP_TARGET_US / 1000,
            verdict(pass, limit)
        ));
        // Each change's timeline, so a slow one explains itself.
        let ms = |v: Option<u64>| v.map_or("-".into(), |u| format!("{:.0}", u as f64 / 1e3));
        let timeline: Vec<String> = self.cards[1..]
            .iter()
            .enumerate()
            .filter(|(_, c)| c.change_us > 0)
            .map(|(i, c)| {
                if c.sharp_made_us == Some(0) {
                    format!("{}: sharp at once ({:.1} dB), shown {} ms", i + 1, c.first_db, ms(c.sharp_after_us))
                } else {
                    format!(
                        "{}: first {:.1} dB, sharp frame made +{} ms, encode+network {} ms, shown {} ms",
                        i + 1,
                        c.first_db,
                        ms(c.sharp_made_us),
                        ms(c.sharp_hw_us),
                        ms(c.sharp_after_us)
                    )
                }
            })
            .collect();
        if !timeline.is_empty() {
            out.push_str(&format!(
                "    changes: {}
",
                timeline.join(" | ")
            ));
        }
        // Smoothness: judged at the steady rate reached (the typical gap in
        // whole refreshes), which the line states: a host that sends every
        // other refresh on purpose (its encoder's lever) is even, not
        // missing half; a gap longer than that step is a missed picture.
        let period = 1e6 / self.fps as f64;
        let mut beat_us = period;
        let mut gaps: Vec<f64> = self
            .motion_shown
            .windows(2)
            .map(|w| w[1].1.saturating_sub(w[0].1) as f64)
            .collect();
        if gaps.is_empty() {
            out.push_str(
                "  smoothness: no frames shown while scrolling FAIL
",
            );
        } else {
            let mut sorted = gaps.clone();
            sorted.sort_by(|a, b| a.total_cmp(b));
            let step = (sorted[sorted.len() / 2] / period).round().max(1.0);
            let beat = step * period;
            let (mut beats, mut missed) = (0u64, 0u64);
            for &d in &gaps {
                let n = (d / beat).round().max(1.0) as u64;
                beats += n;
                missed += n - 1;
            }
            let mean = gaps.iter().sum::<f64>() / gaps.len() as f64;
            let sd =
                (gaps.iter().map(|d| (d - mean).powi(2)).sum::<f64>() / gaps.len() as f64).sqrt();
            let p99 = sorted[(sorted.len() * 99 / 100).min(sorted.len() - 1)];
            let per_1000 = missed as f64 * 1000.0 / beats.max(1) as f64;
            let pass = per_1000 <= 1.0 && sd < 1000.0 && p99 < 1.5 * beat;
            beat_us = beat;
            // LIMIT: the host's encoder (or the network) typically takes
            // longer than the gap between frames, even at the rate reached.
            // Occasional slow ones (p99) are Glass's to absorb (its frame-rate
            // lever, the jitter buffer): FAIL (a loopback RTX 4070, p50 3.3 ms
            // p99 9.6 ms against 6.1 ms, isn't a hardware limit).
            let (enc, net) = (self.motion_enc.summary(), self.motion_net.summary());
            let limit = if enc.count > 0 && enc.p50_us as f64 > beat * 0.9 {
                Some(format!(
                    "the host's encoder can't keep up: {:.1} ms a frame typically (p99 {:.1}), with {:.1} ms between frames{}",
                    enc.p50_us as f64 / 1e3,
                    enc.p99_us as f64 / 1e3,
                    beat / 1e3,
                    if step > 1.0 { " at this lowered rate" } else { "" }
                ))
            } else if net.count > 0 && net.p50_us as f64 > beat * 0.9 {
                Some(format!(
                    "the network: frames {:.1} ms on the way typically, with {:.1} ms between frames",
                    net.p50_us as f64 / 1e3,
                    beat / 1e3
                ))
            } else {
                None
            };
            out.push_str(&format!(
                "  smoothness: a new picture every {step:.0} refresh{} ({:.0} fps) while scrolling: {missed} of {beats} late ({per_1000:.1} per 1000; target <= 1) | interval sd {:.2} ms (target < 1), p99 {:.2} x the step (target < 1.5) {}
",
                if step > 1.0 { "es" } else { "" },
                self.fps as f64 / step,
                sd / 1e3,
                p99 / beat,
                verdict(pass, limit)
            ));
            if missed > 0 {
                out.push_str(&self.late_causes(beat));
            }
            gaps.clear();
        }
        // Video: each picture against its beat (the slot it was drawn in),
        // from the one before.
        if self.video_shown.len() > 1 {
            let (mut late, mut n) = (0u64, 0u64);
            for w in self.video_shown.windows(2) {
                let beat = (w[1].0 - w[0].0) * VIDEO_FRAME_US;
                let gap = w[1].1.saturating_sub(w[0].1);
                n += 1;
                if gap > beat + VIDEO_LATE_US {
                    late += 1;
                }
            }
            let slots = (VIDEO_US - SETTLE_US) / VIDEO_FRAME_US;
            let expected = slots - slots / VIDEO_HOLD_EVERY;
            let (d, e) = (self.video_delay.summary(), self.video_enc.summary());
            let per_1000 = late as f64 * 1000.0 / n as f64;
            out.push_str(&format!(
                "  video: 30 fps pan, every {VIDEO_HOLD_EVERY}th frame late: {} of ~{expected} pictures shown, {late} over {} ms off the beat ({per_1000:.1} per 1000; target <= 10, proposed) | capture -> screen p50 {:.1} ms, p99 {:.1} ms | host encode p50 {:.1} ms, p99 {:.1} ms, max {:.1} ms {}\n",
                self.video_shown.len(),
                VIDEO_LATE_US / 1000,
                d.p50_us as f64 / 1e3,
                d.p99_us as f64 / 1e3,
                e.p50_us as f64 / 1e3,
                e.p99_us as f64 / 1e3,
                e.max_us as f64 / 1e3,
                if per_1000 <= 10.0 { "PASS" } else { "FAIL" }
            ));
        } else {
            out.push_str("  video: no frames shown FAIL\n");
        }
        // Delay.
        let s = self.latency.summary();
        if s.total == 0 {
            out.push_str("  delay: no answers to input FAIL\n");
        } else {
            let pass = s.p50_us <= 30_000 && s.p99_us <= 60_000;
            // The fastest this setup allows: encode + network, waiting for
            // the host's next frame slot (half a gap typically, a whole one
            // at worst) and for the display's refresh (likewise).
            let (enc, net) = (self.delay_enc.summary(), self.delay_net.summary());
            let floor50 = (enc.p50_us + net.p50_us) as f64 + beat_us / 2.0 + period / 2.0;
            let floor99 = (enc.p99_us + net.p99_us) as f64 + beat_us + period;
            let p50_hw = s.p50_us > 30_000 && floor50 > 30_000.0;
            let p99_hw = s.p99_us > 60_000 && floor99 > 60_000.0;
            let p50_ok = s.p50_us <= 30_000 || p50_hw;
            let p99_ok = s.p99_us <= 60_000 || p99_hw;
            let limit = (enc.count > 0 && p50_ok && p99_ok).then(|| {
                format!(
                    "this setup's fastest is about {:.0} ms typical: encode {:.1} + network {:.1} + the next frame slot {:.1} + the display's refresh {:.1}",
                    floor50 / 1e3,
                    enc.p50_us as f64 / 1e3,
                    net.p50_us as f64 / 1e3,
                    beat_us / 2e3,
                    period / 2e3
                )
            });
            out.push_str(&format!(
                "  delay: input -> screen p50 {:.1} ms, p99 {:.1} ms, max {:.1} ms (n={}; target p50 <= 30, p99 <= 60) {}\n",
                s.p50_us as f64 / 1e3,
                s.p99_us as f64 / 1e3,
                s.max_us as f64 / 1e3,
                s.total,
                verdict(pass, limit)
            ));
        }
        // Delay while copying: the same target; a copy mustn't make typing
        // late.
        let c = self.latency_copy.summary();
        if c.total > 0 {
            out.push_str(&format!(
                "  delay while copying: input -> screen p50 {:.1} ms, p99 {:.1} ms, max {:.1} ms (n={}; target p99 <= 60) {}\n",
                c.p50_us as f64 / 1e3,
                c.p99_us as f64 / 1e3,
                c.max_us as f64 / 1e3,
                c.total,
                if c.p99_us <= 60_000 { "PASS" } else { "FAIL" }
            ));
        }
        // File transfer.
        let mbps = |us: Option<u64>| us.map(|u| FILE_MB as f64 / (u as f64 / 1e6));
        let (down, up) = (mbps(self.down_us), mbps(self.up_us));
        let show = |v: Option<f64>, us: Option<u64>| match (v, us) {
            (Some(v), Some(us)) => format!("{:.1} s ({v:.1} MB/s)", us as f64 / 1e6),
            _ => "didn't finish".into(),
        };
        let pass = down
            .zip(up)
            .is_some_and(|(d, u)| d >= FILE_TARGET_MBPS && u >= FILE_TARGET_MBPS);
        out.push_str(&format!(
            "  file transfer: {FILE_MB} MB to this side in {}, to the host in {} (target: {FILE_TARGET_MBPS:.0} MB/s each way, proposed){} {}\n",
            show(down, self.down_us),
            show(up, self.up_us),
            self.file_error.map(|e| format!(" | {e}")).unwrap_or_default(),
            if pass { "PASS" } else { "FAIL" }
        ));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_scrolling_pictures_get_a_cause() {
        let mut sc = Scorecard::new(1280, 720, 60);
        let beat = 16_667u64;
        // (capture, encode, network, shown): on time, then one late for
        // each cause.
        let frames = [
            (0, 5_000, 3_000, 20_000),
            (beat, 5_000, 3_000, 20_000 + beat),
            // The host captured nothing for two beats.
            (3 * beat, 5_000, 3_000, 20_000 + 3 * beat),
            // The network held one 20 ms.
            (4 * beat, 5_000, 23_000, 40_000 + 4 * beat),
            (5 * beat, 5_000, 3_000, 20_000 + 5 * beat),
            // This viewer held one 20 ms.
            (6 * beat, 5_000, 3_000, 40_000 + 6 * beat),
        ];
        for (c, e, n, sh) in frames {
            sc.motion_frames.push((c, e, n));
            sc.motion_shown.push((c, sh));
        }
        let r = sc.late_causes(beat as f64);
        assert!(r.contains("captured none in time 1,"), "{r}");
        assert!(r.contains("the network 1,"), "{r}");
        assert!(r.contains("display) 1"), "{r}");
    }

    #[test]
    fn timeline_covers_each_part_in_order() {
        assert_eq!(phase_at(0, 60), Phase::Still { card: 0 });
        assert_eq!(phase_at(WARMUP_US, 60), Phase::Still { card: 1 });
        assert_eq!(
            phase_at(MOTION_START_US - 1, 60),
            Phase::Still { card: CARDS }
        );
        assert_eq!(
            phase_at(MOTION_START_US + 1_000_000, 60),
            Phase::Motion { frame: 60 }
        );
        assert_eq!(phase_at(VIDEO_START_US, 60), Phase::Video { frame: 0 });
        // The 15th slot holds the 14th picture; the 16th moves on.
        let slot = |n: u64| VIDEO_START_US + n * VIDEO_FRAME_US + 1;
        assert_eq!(phase_at(slot(13), 60), Phase::Video { frame: 13 });
        assert_eq!(phase_at(slot(14), 60), Phase::Video { frame: 13 });
        assert_eq!(phase_at(slot(15), 60), Phase::Video { frame: 14 });
        assert_eq!(phase_at(LATENCY_START_US, 60), Phase::Latency);
        assert_eq!(phase_at(END_US, 60), Phase::Done);
        assert_eq!(next_change_us(0, 60), Some(16_666));
        assert_eq!(next_change_us(WARMUP_US, 60), Some(WARMUP_US + CARD_US));
        assert_eq!(next_change_us(END_US, 60), None);
    }

    #[test]
    fn exact_luma_scores_99_and_a_level_off_about_48() {
        let s = Scene::new(64, 48);
        let off = s.offset(Phase::Still { card: 2 });
        let mut y = vec![0u8; 64 * 48];
        s.fill_video_y(off, None, None, &mut y, 64);
        assert_eq!(s.psnr_y(off, &y, 64), 99.0);
        for v in y.iter_mut() {
            *v = v.saturating_add(1);
        }
        let db = s.psnr_y(off, &y, 64);
        assert!((47.5..48.5).contains(&db), "{db}");
        // Another card is far off.
        assert!(s.psnr_y(s.offset(Phase::Still { card: 3 }), &y, 64) < 20.0);
    }

    #[test]
    fn scores_a_run() {
        let fps = 100;
        let (w, h) = (320, 48);
        let mut sc = Scorecard::new(w, h, fps);
        let t0 = 1_000_000u64;
        let mut y = vec![0u8; (w * h) as usize];
        // Warm-up frames: one captured late, one far off, two on time.
        let warm = sc.scene.offset(Phase::Still { card: 0 });
        for (age, at) in [
            (1200, 1_203_000),
            (900, 5_000_000),
            (1500, 1_500_000),
            (1600, 1_600_000),
            (1700, 1_700_000),
        ] {
            sc.scene
                .fill_video_y(warm, None, Some(age), &mut y, w as usize);
            sc.picture(t0 + at, &y, w as usize);
        }
        assert_eq!(sc.scene_time(t0 + 2_000_000), Some(2_000_000));
        // Each card: a blurry first frame, then the exact picture 100 ms on.
        for card in 1..=CARDS {
            let at = t0 + WARMUP_US + (card as u64 - 1) * CARD_US;
            let off = sc.scene.offset(Phase::Still { card });
            sc.scene.fill_video_y(off, None, None, &mut y, w as usize);
            let blurry: Vec<u8> = y.iter().map(|v| v.saturating_add(9)).collect();
            sc.picture(at, &blurry, w as usize);
            sc.presented(at, at + 20_000, None);
            sc.picture(at + 100_000, &y, w as usize);
            sc.presented(at + 100_000, at + 120_000, None);
        }
        // A frame every refresh while scrolling, one refresh missed.
        let mut shown = t0 + MOTION_START_US + SETTLE_US;
        for i in 0..900 {
            sc.presented(shown - 15_000, shown, None);
            shown += if i == 400 { 20_000 } else { 10_000 };
        }
        // Inputs answered in 25 ms.
        for i in 0..80 {
            let at = t0 + LATENCY_START_US + SETTLE_US + i * 100_000;
            sc.presented(at, at + 20_000, Some(at - 5_000));
        }
        let r = sc.report("test");
        assert!(
            r.contains("6 of 6 changes reached 45 dB, after p50 120 ms"),
            "{r}"
        );
        assert!(
            r.contains("sharpness") && r.lines().nth(1).unwrap().ends_with("PASS"),
            "{r}"
        );
        assert!(
            r.contains("every 1 refresh (100 fps) while scrolling: 1 of"),
            "{r}"
        );
        assert!(r.contains("delay: input -> screen p50 25.0 ms"), "{r}");
    }

    #[test]
    fn a_slow_encoder_is_a_limit_not_a_fail() {
        let (w, h, fps) = (320, 48, 100);
        let mut sc = Scorecard::new(w, h, fps);
        let t0 = 1_000_000u64;
        let mut y = vec![0u8; (w * h) as usize];
        let warm = sc.scene.offset(Phase::Still { card: 0 });
        for (age, at) in [
            (1500u16, 1_500_000u64),
            (1600, 1_600_000),
            (1700, 1_700_000),
        ] {
            sc.scene
                .fill_video_y(warm, None, Some(age), &mut y, w as usize);
            sc.picture(t0 + at, &y, w as usize);
        }
        // Scrolling: 25 ms encodes, 10 ms refreshes, frames 20-30 ms apart.
        let mut shown = t0 + MOTION_START_US + SETTLE_US;
        for i in 0..300 {
            sc.frame_times(shown - 30_000, 25_000, 3_000);
            sc.presented(shown - 30_000, shown, None);
            shown += if i % 3 == 0 { 30_000 } else { 20_000 };
        }
        let r = sc.report("test");
        let line = r.lines().find(|l| l.contains("smoothness")).unwrap();
        assert!(
            line.ends_with(")") && line.contains("LIMIT (the host's encoder can't keep up"),
            "{line}"
        );
    }
}
