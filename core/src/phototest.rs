//! The photo test (ADR 0042): how quickly photos sharpen in the host's own
//! image viewer, the way someone flicking through pictures sees it, with
//! the sharpening rules' trial values compared in one run.
//!
//! The scorecard (ADR 0033) streams a test scene the viewer knows, so it
//! can score every picture against the original. A real app's picture isn't
//! known to the viewer, so here the host is asked, once each photo has
//! settled, for a near-lossless copy of what's on its screen (`Tune`
//! [`TUNE_REFERENCE`]): every picture shown before it is scored against that.
//!
//! The run, driven from the viewer with ordinary input:
//! - the host copies a few of Windows' own wallpaper photos into
//!   `%PUBLIC%\Glass\photos` ([`TUNE_PHOTOS`]);
//! - Win+R, `%public%/glass/photos/p01.jpg`, Enter: the first opens in the
//!   host's default image viewer;
//! - for each trial: its values, then [`IMAGES`] flicks with the arrow keys
//!   (three on, three back, so it never runs off the end of the folder),
//!   each held [`IMAGE_US`];
//! - Esc closes it (JPEGView; not Alt+F4: when the photo didn't open,
//!   that closed whatever was in front, Glass's own window on 2026-12-10).
//!
//! Hosts that don't know the keys ignore them; the report then says no
//! reference came.

use crate::protocol::{TUNE_PHOTOS, TUNE_REFERENCE};
/// "Visually lossless" (SPEC §0), here against the near-lossless copy.
use crate::scorecard::SHARP_DB;
use std::collections::VecDeque;

/// Flicks a trial.
const IMAGES: usize = 6;
/// Each photo is held this long...
const IMAGE_US: u64 = 2_800_000;
/// ...the reference is asked for this long after the flick...
const REFERENCE_AFTER_US: u64 = 2_000_000;
/// ...and the last picture that comes more than this after asking is
/// taken as it (the host sends it at once, and nothing after it on a still
/// screen; one sent before the ask may still be on its way just after).
const REFERENCE_SETTLE_US: u64 = 20_000;
/// Two settled pictures this close are the same photo (the flick didn't
/// move on): not counted.
const SAME_DB: f64 = 40.0;
/// The new photo is there, if soft (the last one against it is far below).
const SHOWN_DB: f64 = 30.0;

/// A trial: its name and `Tune` values.
pub type Trial = (String, Vec<(u8, u32)>);
/// Which pictures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// Windows' wallpapers, copied on the host (`Tune` 18 = 1).
    Wallpapers,
    /// Detailed 2700x1800 JPEGs drawn on the host (`Tune` 18 = 2).
    Detail,
    /// The browser test (m5-test140): a long page of text and the detailed
    /// photos in the default browser (Edge until m5-test145) (`Tune` 18 = 3), paged with Page Down and Page Up.
    Page,
    /// Photos from a folder on the viewer, sent to the host at the start
    /// (the session's file copy, as a paste would) as p01.<ext> ...: these
    /// copies, made on the viewer in a temporary folder.
    Own(Vec<std::path::PathBuf>),
}

/// A run: its pictures and trials.
pub type Plan = (Source, Vec<Trial>);

/// The viewer: copies of up to 8 pictures from `folder` (by name), named
/// p01.<ext> ... in a new temporary folder, ready to send.
pub fn own_photos(folder: &std::path::Path) -> std::io::Result<Vec<std::path::PathBuf>> {
    let mut found: Vec<std::path::PathBuf> = std::fs::read_dir(folder)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension().is_some_and(|x| {
                let x = x.to_string_lossy().to_lowercase();
                [
                    "jpg", "jpeg", "png", "webp", "bmp", "tif", "tiff", "gif", "heic",
                ]
                .contains(&x.as_str())
            })
        })
        .collect();
    found.sort();
    found.truncate(8);
    if found.len() < 4 {
        return Err(std::io::Error::other(format!(
            "{} has {} pictures; the test flicks 3 on and 3 back, so it needs 4 or more",
            folder.display(),
            found.len()
        )));
    }
    let dir = std::env::temp_dir().join(format!("glass-photos-{}", crate::clock::now_us()));
    std::fs::create_dir_all(&dir)?;
    let mut out = Vec::new();
    for (i, p) in found.iter().enumerate() {
        let ext = p.extension().unwrap().to_string_lossy().to_lowercase();
        let to = dir.join(format!("p{:02}.{ext}", i + 1));
        std::fs::copy(p, &to)?;
        out.push(to);
    }
    Ok(out)
}

/// Where the host keeps the viewer's photos: `%PUBLIC%\Glass\mine` (any
/// user can read it, whichever account the host runs as).
fn mine_dir() -> std::path::PathBuf {
    match std::env::var_os("PUBLIC") {
        Some(p) => std::path::PathBuf::from(p).join("Glass").join("mine"),
        None => std::env::temp_dir().join("glass-mine"),
    }
}

/// Files in `dir`'s folders, moved up into it.
fn lift_files(dir: &std::path::Path) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for sub in rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()) {
        if let Ok(files) = std::fs::read_dir(&sub) {
            for f in files.flatten() {
                let _ = std::fs::rename(f.path(), dir.join(f.file_name()));
            }
        }
        let _ = std::fs::remove_dir_all(&sub);
    }
}

/// Host, in a trials session (`CAP_TRIALS`): take the photos the viewer
/// sends into [`mine_dir`] (emptied first: only this run's), and keep
/// them. Ends with the session (or after 15 minutes).
pub fn host_take_photos(clip: std::sync::Weak<crate::clipboard::ClipLink>) {
    let _ = std::thread::Builder::new()
        .name("glass-photos-take".into())
        .spawn(move || {
            let until = crate::clock::now_us() + 900_000_000;
            let dir = mine_dir();
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::create_dir_all(&dir);
            if let Some(c) = clip.upgrade() {
                c.set_file_dir(Some(dir.clone()));
            }
            while crate::clock::now_us() < until {
                let Some(c) = clip.upgrade() else { break };
                if let Some(o) = c.take_offer() {
                    let _ = c.fetch_wait(o.id, std::time::Duration::from_secs(180));
                    // A paste lands in a folder of its own: up into `dir`,
                    // where the viewer opens p01.
                    lift_files(&dir);
                }
                drop(c);
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        });
}

/// What the viewer should do now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// A HID key, down or up.
    Key(u8, bool),
    /// A `Tune` to the host.
    Tune(u8, u32),
}

const LEFT_GUI: u8 = 0xE3;
const LEFT_SHIFT: u8 = 0xE1;
const KEY_R: u8 = 0x15;
const ENTER: u8 = 0x28;
const ESCAPE: u8 = 0x29;
const RIGHT: u8 = 0x4F;
const LEFT: u8 = 0x50;
/// What's typed into Run: forward slashes and `%public%` because their keys
/// are the same on US and UK layouts (`\` and `:` aren't, or need more).
const OPEN: &str = "%public%/glass/photos/p01.jpg";
const OPEN_DETAIL: &str = "%public%/glass/photos-detail/p01.jpg";
/// The page in the host's default browser (m5-test145; Edge before): the
/// user's is Brave, and a browser test should measure the one they use.
/// The Run box opens a file with its default app, as the photos do.
const OPEN_PAGE: &str = "%public%/glass/page/index.html";

const PAGE_DOWN: u8 = 0x4E;
const PAGE_UP: u8 = 0x4B;
const LEFT_CTRL: u8 = 0xE0;
const KEY_W: u8 = 0x1A;
/// The browser test's scroll: frames in this long after the key count
/// towards its longest gap (Edge's smooth scroll takes ~150 ms).
const SCROLL_US: u64 = 400_000;

/// A character's HID key and whether it needs Shift (the few `OPEN` uses).
fn hid_of(c: char) -> Option<(u8, bool)> {
    Some(match c {
        'a'..='z' => (0x04 + (c as u8 - b'a'), false),
        '1'..='9' => (0x1E + (c as u8 - b'1'), false),
        '0' => (0x27, false),
        '%' => (0x22, true),
        '/' => (0x38, false),
        '.' => (0x37, false),
        '-' => (0x2D, false),
        '_' => (0x2D, true),
        ' ' => (0x2C, false),
        _ => return None,
    })
}

struct Image {
    trial: usize,
    key_at: u64,
    ref_at: u64,
    end_at: u64,
    /// (µs after the flick, centre crop of the luma).
    frames: Vec<(u64, Vec<u8>)>,
    reference: Option<Vec<u8>>,
    scored: bool,
    /// Sharp this long after the flick; `None`: never.
    sharp_after: Option<u64>,
    /// The photo first there (soft or not) this long after the flick: the
    /// host's own viewer's share of the wait is up to here.
    shown_after: Option<u64>,
    /// The last picture before the reference, against it (dB).
    last_db: f64,
    /// The longest wait for a new picture while it moves (until it is there, within [`SCROLL_US`], µs).
    scroll_gap: Option<u64>,
    /// No reference came, or the photo didn't change: not counted.
    skipped: Option<&'static str>,
}

pub struct PhotoTest {
    trials: Vec<Trial>,
    script: VecDeque<(u64, Action)>,
    images: Vec<Image>,
    end_at: u64,
    started: bool,
    crop: Option<(usize, usize, usize, usize)>,
    last_reference: Option<Vec<u8>>,
    /// `GLASS_PHOTO_DUMP` (a folder): each reference's whole picture saved
    /// as a PGM, to see what the host showed.
    dump: Option<std::path::PathBuf>,
    source: Source,
    /// The browser test's check that the page opened (m5-test146): a
    /// picture of the screen before the Run box, one after the wait, and
    /// whether they differ. In m5-test145's first Brave run 5 of 6 keys
    /// changed nothing and the closing Ctrl+W went to whatever was in front;
    /// now nothing more is sent unless the screen changed.
    page_check: Option<PageCheck>,
}

#[derive(Debug, Default)]
struct PageCheck {
    before_at: u64,
    after_at: u64,
    before: Option<Vec<u8>>,
    /// `Some(true)`: the page opened; `Some(false)`: it didn't (stopped).
    opened: Option<bool>,
    /// Warm-up (m5-test147): a Page Down that must scroll before the trials.
    /// In m5-test146's suite Brave from cold had opened the page after 15 s
    /// but took no keys yet (1 of 6 counted); straight after, warm, 6 of 6.
    /// When each try's picture is due (µs), how many were looked at, the
    /// picture to compare with, and whether one scrolled.
    warm_at: [u64; WARM_TRIES],
    warm_done: usize,
    last: Option<Vec<u8>>,
    scrolled: Option<bool>,
}

/// Warm-up tries, this far apart (µs): up to ~18 s for a browser from cold.
const WARM_TRIES: usize = 6;
const WARM_EVERY_US: u64 = 3_000_000;
/// A try's picture this long after its Page Down (µs).
const WARM_PICTURE_US: u64 = 1_500_000;
const NOT_SCROLLED: &str = "the page opened but didn't scroll on Page Down (the browser didn't take keys), so the trials weren't run and nothing was closed";

/// A check picture is looked for this long after it's due.
const CHECK_WINDOW_US: u64 = 1_000_000;
/// Why the browser test stopped (the report's "not counted").
const NOT_OPENED: &str = "the browser didn't open the page (the screen didn't change after the Run box), so no keys were sent and nothing was closed";
const NO_CHECK: &str =
    "no picture came to check the page opened, so no keys were sent and nothing was closed";

impl PhotoTest {
    /// `trials`: (name, `Tune` values) each; none runs the defaults once.
    pub fn new((source, trials): Plan) -> Self {
        let trials = if trials.is_empty() {
            vec![("defaults".to_string(), Vec::new())]
        } else {
            trials
        };
        Self {
            trials,
            script: VecDeque::new(),
            images: Vec::new(),
            end_at: u64::MAX,
            started: false,
            crop: None,
            last_reference: None,
            dump: std::env::var_os("GLASS_PHOTO_DUMP").map(Into::into),
            source,
            page_check: None,
        }
    }

    fn plan(&mut self, t0: u64) {
        let mut s: Vec<(u64, Action)> = Vec::new();
        let open = match &self.source {
            Source::Wallpapers => OPEN.to_string(),
            Source::Detail => OPEN_DETAIL.to_string(),
            Source::Page => OPEN_PAGE.to_string(),
            Source::Own(files) => format!(
                "%public%/glass/mine/{}",
                files
                    .first()
                    .and_then(|f| f.file_name())
                    .map_or("p01.jpg".into(), |n| n.to_string_lossy().to_lowercase())
            ),
        };
        match self.source {
            Source::Wallpapers => s.push((t0, Action::Tune(TUNE_PHOTOS, 1))),
            Source::Detail => s.push((t0, Action::Tune(TUNE_PHOTOS, 2))),
            Source::Page => s.push((t0, Action::Tune(TUNE_PHOTOS, 3))),
            Source::Own(_) => {}
        }
        // Detailed pictures are drawn on the host the first time (kept
        // after): all of them must be there before the viewer lists the
        // folder.
        let mut t = t0
            + if matches!(self.source, Source::Detail | Source::Page) {
                12_000_000
            } else {
                2_500_000
            };
        let mut reference = 0u32;
        let page = self.source == Source::Page;
        if page {
            // The screen before: a reference picture of it.
            reference += 1;
            s.push((t - 1_500_000, Action::Tune(TUNE_REFERENCE, reference)));
            self.page_check = Some(PageCheck {
                before_at: t - 1_500_000 + REFERENCE_SETTLE_US,
                ..Default::default()
            });
        }
        for a in [
            Action::Key(LEFT_GUI, true),
            Action::Key(KEY_R, true),
            Action::Key(KEY_R, false),
            Action::Key(LEFT_GUI, false),
        ] {
            s.push((t, a));
            t += 30_000;
        }
        t += 800_000; // the Run box opening
        for c in open.chars() {
            let Some((hid, shift)) = hid_of(c) else {
                continue;
            };
            if shift {
                s.push((t, Action::Key(LEFT_SHIFT, true)));
            }
            s.push((t + 5_000, Action::Key(hid, true)));
            s.push((t + 20_000, Action::Key(hid, false)));
            if shift {
                s.push((t + 25_000, Action::Key(LEFT_SHIFT, false)));
            }
            t += 40_000;
        }
        s.push((t, Action::Key(ENTER, true)));
        s.push((t + 20_000, Action::Key(ENTER, false)));
        // The viewer opening; Edge from cold takes longer (m5-test140's
        // first run: the keys came before it was ready).
        t += if page { 8_000_000 } else { 4_000_000 };
        if page {
            // No Win+Up (m5-test145-148): on a window already maximised,
            // Windows 11 snapped it to the top half (the user's Brave), the
            // middle of the screen showed the desktop, and the steps read
            // "didn't change". The browser opens as the user left it.
            t += 1_000_000;
            // The screen after: it must differ from before, or the test
            // stops here (see `PageCheck`).
            reference += 1;
            s.push((t, Action::Tune(TUNE_REFERENCE, reference)));
            if let Some(c) = self.page_check.as_mut() {
                c.after_at = t + REFERENCE_SETTLE_US;
            }
            t += CHECK_WINDOW_US + 200_000;
            // Warm-up: Page Down until the page scrolls (see `PageCheck`).
            // Once one does, the rest of the tries go and everything after
            // moves earlier.
            for k in 0..WARM_TRIES {
                s.push((t, Action::Key(PAGE_DOWN, true)));
                s.push((t + 30_000, Action::Key(PAGE_DOWN, false)));
                reference += 1;
                s.push((t + WARM_PICTURE_US, Action::Tune(TUNE_REFERENCE, reference)));
                if let Some(c) = self.page_check.as_mut() {
                    c.warm_at[k] = t + WARM_PICTURE_US + REFERENCE_SETTLE_US;
                }
                t += WARM_EVERY_US;
            }
        }
        for (i, (_, values)) in self.trials.iter().enumerate() {
            for &(k, v) in values {
                s.push((t, Action::Tune(k, v)));
            }
            t += 500_000;
            for n in 0..IMAGES {
                let key = match (page, n < IMAGES / 2) {
                    (false, true) => RIGHT,
                    (false, false) => LEFT,
                    (true, true) => PAGE_DOWN,
                    (true, false) => PAGE_UP,
                };
                s.push((t, Action::Key(key, true)));
                s.push((t + 30_000, Action::Key(key, false)));
                reference += 1;
                s.push((
                    t + REFERENCE_AFTER_US,
                    Action::Tune(TUNE_REFERENCE, reference),
                ));
                self.images.push(Image {
                    trial: i,
                    key_at: t,
                    ref_at: t + REFERENCE_AFTER_US,
                    end_at: t + IMAGE_US,
                    frames: Vec::new(),
                    reference: None,
                    scored: false,
                    sharp_after: None,
                    shown_after: None,
                    last_db: 0.0,
                    scroll_gap: None,
                    skipped: None,
                });
                t += IMAGE_US;
            }
        }
        if page {
            // Ctrl+W: the tab (Edge's window too if it's the only one).
            s.push((t, Action::Key(LEFT_CTRL, true)));
            s.push((t + 20_000, Action::Key(KEY_W, true)));
            s.push((t + 40_000, Action::Key(KEY_W, false)));
            s.push((t + 60_000, Action::Key(LEFT_CTRL, false)));
        } else {
            s.push((t, Action::Key(ESCAPE, true)));
            s.push((t + 30_000, Action::Key(ESCAPE, false)));
        }
        t += 90_000;
        self.end_at = t + 1_000_000;
        s.sort_by_key(|x| x.0);
        self.script = s.into();
    }

    /// Call often (every few ms): what to do now. The run starts on the
    /// first call.
    pub fn step(&mut self, now: u64) -> Vec<Action> {
        if !self.started {
            self.started = true;
            self.plan(now);
        }
        let mut out = Vec::new();
        let check_late = self.page_check.as_ref().is_some_and(|c| {
            c.opened.is_none() && c.after_at > 0 && now >= c.after_at + CHECK_WINDOW_US
        });
        if check_late {
            self.stop_page(now, NO_CHECK);
        }
        let warm_over = self.page_check.as_ref().is_some_and(|c| {
            c.opened == Some(true)
                && c.scrolled.is_none()
                && now >= c.warm_at[WARM_TRIES - 1] + CHECK_WINDOW_US
        });
        if warm_over {
            self.stop_page(now, NOT_SCROLLED);
        }
        while self.script.front().is_some_and(|x| x.0 <= now) {
            out.push(self.script.pop_front().unwrap().1);
        }
        self.score_due(now);
        out
    }

    pub fn finished(&self, now: u64) -> bool {
        self.started && now >= self.end_at
    }

    /// A decoded picture is wanted (copying one back from the GPU costs).
    pub fn wants_picture(&self, now: u64) -> bool {
        if let Some(c) = &self.page_check {
            let due = |at: u64| at > 0 && now >= at && now < at + CHECK_WINDOW_US;
            if (c.before.is_none() && due(c.before_at)) || (c.opened.is_none() && due(c.after_at)) {
                return true;
            }
            if c.opened == Some(true) && c.scrolled.is_none() && c.warm_at.iter().any(|&at| due(at))
            {
                return true;
            }
        }
        self.images
            .iter()
            .any(|i| !i.scored && now >= i.key_at && now < i.end_at)
    }

    /// A decoded picture's luma (`width` bytes a row) at `now`.
    pub fn picture(&mut self, now: u64, luma: &[u8], width: usize) {
        if width == 0 || luma.len() < width {
            return;
        }
        let height = luma.len() / width;
        let (cx, cy, cw, ch) = *self.crop.get_or_insert_with(|| {
            let cw = (width / 2).min(768);
            let ch = (height / 2).min(432);
            ((width - cw) / 2, (height - ch) / 2, cw, ch)
        });
        if cx + cw > width || cy + ch > height {
            return; // another size since: not comparable
        }
        let mut stop = None;
        let mut warmed = None;
        if let Some(c) = self.page_check.as_mut() {
            let due = |at: u64| at > 0 && now >= at && now < at + CHECK_WINDOW_US;
            let crop_of = || {
                let mut crop = Vec::with_capacity(cw * ch);
                for y in cy..cy + ch {
                    crop.extend_from_slice(&luma[y * width + cx..y * width + cx + cw]);
                }
                crop
            };
            if c.before.is_none() && due(c.before_at) {
                c.before = Some(crop_of());
                return;
            }
            if c.opened == Some(true) && c.scrolled.is_none() {
                // A warm-up try's picture: did the page move?
                while c.warm_done < WARM_TRIES && now >= c.warm_at[c.warm_done] + CHECK_WINDOW_US {
                    c.warm_done += 1; // its picture never came
                }
                if c.warm_done < WARM_TRIES && due(c.warm_at[c.warm_done]) {
                    let pic = crop_of();
                    let moved = c.last.as_ref().is_some_and(|l| psnr(l, &pic) <= SAME_DB);
                    c.last = Some(pic);
                    c.warm_done += 1;
                    if moved {
                        c.scrolled = Some(true);
                        warmed = Some(c.warm_done);
                    }
                }
            }
            if c.opened.is_none() && due(c.after_at) {
                let after = crop_of();
                let why = match &c.before {
                    None => Some(NO_CHECK),
                    Some(b) if psnr(b, &after) > SAME_DB => Some(NOT_OPENED),
                    Some(_) => None,
                };
                c.last = Some(after);
                match why {
                    Some(w) => stop = Some(w),
                    None => c.opened = Some(true),
                }
            }
        }
        if let Some(w) = stop {
            self.stop_page(now, w);
            return;
        }
        if let Some(done) = warmed {
            // Warm: drop the tries left and start the trials soon.
            let left = (WARM_TRIES - done) as u64 * WARM_EVERY_US;
            self.script.retain(|(at, a)| {
                !(*at < now + left
                    && matches!(
                        a,
                        Action::Key(PAGE_DOWN, _) | Action::Tune(TUNE_REFERENCE, _)
                    ))
            });
            self.shift_earlier(left);
            return;
        }
        let Some(img) = self
            .images
            .iter_mut()
            .find(|i| !i.scored && now >= i.key_at && now < i.end_at)
        else {
            return;
        };
        let mut crop = Vec::with_capacity(cw * ch);
        for y in cy..cy + ch {
            crop.extend_from_slice(&luma[y * width + cx..y * width + cx + cw]);
        }
        if now >= img.ref_at + REFERENCE_SETTLE_US {
            {
                if let Some(d) = &self.dump {
                    let n = img.key_at / 1000;
                    let mut f = format!("P5 {width} {height} 255\n").into_bytes();
                    f.extend_from_slice(&luma[..width * height]);
                    let _ = std::fs::write(d.join(format!("ref-{n}.pgm")), f);
                }
            }
            img.reference = Some(crop);
        } else if now < img.ref_at {
            img.frames.push((now - img.key_at, crop));
        }
    }

    /// Everything still to come moves `by` µs earlier (the warm-up ended
    /// early).
    fn shift_earlier(&mut self, by: u64) {
        for (at, _) in self.script.iter_mut() {
            *at = at.saturating_sub(by);
        }
        for img in self.images.iter_mut().filter(|i| !i.scored) {
            img.key_at = img.key_at.saturating_sub(by);
            img.ref_at = img.ref_at.saturating_sub(by);
            img.end_at = img.end_at.saturating_sub(by);
        }
        self.end_at = self.end_at.saturating_sub(by);
    }

    /// The browser test stops: nothing more is sent (no keys, no Ctrl+W),
    /// and every step is "not counted" with why.
    fn stop_page(&mut self, now: u64, why: &'static str) {
        if let Some(c) = self.page_check.as_mut() {
            c.opened = Some(false);
        }
        self.script.clear();
        self.end_at = now + 500_000;
        for img in self.images.iter_mut() {
            img.scored = true;
            img.skipped = Some(why);
        }
    }

    fn score_due(&mut self, now: u64) {
        for img in self.images.iter_mut() {
            if img.scored || now < img.end_at {
                continue;
            }
            img.scored = true;
            let frames = std::mem::take(&mut img.frames);
            let Some(reference) = img.reference.take() else {
                img.skipped = Some("no reference came");
                continue;
            };
            let unchanged = self
                .last_reference
                .as_ref()
                .is_some_and(|prev| psnr(prev, &reference) > SAME_DB);
            if let Some(d) = &self.dump {
                use std::io::Write;
                if let Ok(mut f) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(d.join("timeline.txt"))
                {
                    let line: Vec<String> = frames
                        .iter()
                        .map(|(t, f)| format!("{}:{:.1}", t / 1000, psnr(f, &reference)))
                        .collect();
                    let _ = writeln!(
                        f,
                        "trial {} key {} n {}: {}",
                        img.trial,
                        img.key_at / 1000,
                        frames.len(),
                        line.join(" ")
                    );
                }
            }
            if unchanged {
                img.skipped = Some("the photo didn't change");
            } else {
                img.sharp_after = frames
                    .iter()
                    .find(|(_, f)| psnr(f, &reference) >= SHARP_DB)
                    .map(|(t, _)| *t);
                img.shown_after = frames
                    .iter()
                    .find(|(_, f)| psnr(f, &reference) >= SHOWN_DB)
                    .map(|(t, _)| *t);
                img.last_db = frames.last().map_or(0.0, |(_, f)| psnr(f, &reference));
                // Gaps while it moves: up to the picture being there (soft
                // or not), within [`SCROLL_US`]. Until m5-test149 the whole
                // 400 ms counted, so the still spell before the sharp copy
                // (~85 ms: the 60 ms wait and its encode) read as a scroll
                // stall; Brave's own frames came every 5-15 ms (QUIETPC,
                // m5-test146's dump).
                let moving_until = img.shown_after.unwrap_or(SCROLL_US).min(SCROLL_US);
                let early: Vec<u64> = frames
                    .iter()
                    .map(|f| f.0)
                    .filter(|&t| t <= moving_until)
                    .collect();
                img.scroll_gap = early.windows(2).map(|w| w[1] - w[0]).max();
            }
            self.last_reference = Some(reference);
        }
    }

    /// The results, a line a trial.
    pub fn report(&self) -> String {
        let page = self.source == Source::Page;
        let mut out = if page {
            format!(
                "browser (m5-test140): {IMAGES} Page Down/Up a setting in the host's default browser (Edge until m5-test145; text and photos); sharp = {SHARP_DB:.0} dB against a near-lossless copy of the settled page; scroll = the longest wait for a new picture while it moves (until it's there, at most {} ms)\n",
                SCROLL_US / 1000
            )
        } else {
            format!(
                "photos (ADR 0042): {IMAGES} flicks a setting in the host's own image viewer; sharp = {SHARP_DB:.0} dB against a near-lossless copy of the settled photo\n"
            )
        };
        for (i, (name, _)) in self.trials.iter().enumerate() {
            let imgs: Vec<&Image> = self
                .images
                .iter()
                .filter(|m| m.trial == i && m.scored)
                .collect();
            let counted: Vec<&&Image> = imgs.iter().filter(|m| m.skipped.is_none()).collect();
            let mut times: Vec<u64> = counted.iter().filter_map(|m| m.sharp_after).collect();
            times.sort_unstable();
            let never: Vec<f64> = counted
                .iter()
                .filter(|m| m.sharp_after.is_none())
                .map(|m| m.last_db)
                .collect();
            let mut shown: Vec<u64> = counted.iter().filter_map(|m| m.shown_after).collect();
            shown.sort_unstable();
            let mut gap: Vec<u64> = counted
                .iter()
                .filter_map(|m| Some(m.sharp_after? - m.shown_after?))
                .collect();
            gap.sort_unstable();
            let p50 = |v: &[u64]| {
                v.get(v.len() / 2)
                    .map_or("-".into(), |x| (x / 1000).to_string())
            };
            let worst = |v: &[u64]| v.last().map_or("-".into(), |x| (x / 1000).to_string());
            let split = format!(
                " | there (soft or not) p50 {} ms, worst {}; then sharp p50 {} ms more, worst {}",
                p50(&shown),
                worst(&shown),
                p50(&gap),
                worst(&gap)
            );
            let mut gaps: Vec<u64> = counted.iter().filter_map(|m| m.scroll_gap).collect();
            gaps.sort_unstable();
            let scroll = if page {
                format!(
                    " | scroll gap p50 {} ms, worst {}",
                    p50(&gaps),
                    worst(&gaps)
                )
            } else {
                String::new()
            };
            let skipped: Vec<&str> = imgs.iter().filter_map(|m| m.skipped).collect();
            let timing = if times.is_empty() {
                String::new()
            } else {
                format!(
                    ", after p50 {} ms, worst {} ms",
                    times[times.len() / 2] / 1000,
                    times[times.len() - 1] / 1000
                )
            };
            let soft = if never.is_empty() {
                String::new()
            } else {
                let worst = never.iter().cloned().fold(f64::INFINITY, f64::min);
                format!(" (left at {worst:.1} dB or better)")
            };
            let skip = if skipped.is_empty() {
                String::new()
            } else {
                format!(" | not counted {}: {}", skipped.len(), skipped[0])
            };
            out.push_str(&format!(
                "  {name:<22} {} of {} sharp{timing}{split}{scroll} | never sharp {}{soft}{skip}\n",
                times.len(),
                counted.len(),
                never.len()
            ));
        }
        out
    }
}

/// PSNR (dB) of two same-size luma crops; 99 if identical.
fn psnr(a: &[u8], b: &[u8]) -> f64 {
    let n = a.len().min(b.len());
    if n == 0 {
        return 0.0;
    }
    let sum: u64 = a[..n]
        .iter()
        .zip(&b[..n])
        .map(|(&x, &y)| {
            let d = x as i64 - y as i64;
            (d * d) as u64
        })
        .sum();
    if sum == 0 {
        return 99.0;
    }
    10.0 * (255.0f64 * 255.0 / (sum as f64 / n as f64)).log10()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picture(w: usize, h: usize, seed: u8, noise: u8) -> Vec<u8> {
        (0..w * h)
            .map(|i| {
                let base = ((i * 7 + seed as usize * 31) % 200) as u8 + 20;
                base.wrapping_add(if i % 3 == 0 { noise } else { 0 })
            })
            .collect()
    }

    /// The script opens the photo, flicks, asks for a reference each time,
    /// and closes the viewer; it never runs ahead of the clock.
    #[test]
    fn script_runs_in_order() {
        let mut t = PhotoTest::new((Source::Wallpapers, Vec::new()));
        let first = t.step(1_000);
        assert_eq!(first, vec![Action::Tune(TUNE_PHOTOS, 1)]);
        let mut all = first;
        let mut now = 1_000;
        while !t.finished(now) {
            now += 10_000;
            all.extend(t.step(now));
        }
        let refs = all
            .iter()
            .filter(|a| matches!(a, Action::Tune(k, _) if *k == TUNE_REFERENCE))
            .count();
        assert_eq!(refs, IMAGES);
        assert!(all.contains(&Action::Key(RIGHT, true)));
        assert!(all.contains(&Action::Key(ESCAPE, true)));
        // Every key that goes down comes up.
        for a in &all {
            if let Action::Key(k, true) = a {
                assert!(all.contains(&Action::Key(*k, false)), "{k:#x}");
            }
        }
    }

    /// The browser test sends nothing after the Run box (no Page Down, no
    /// Ctrl+W) when the screen didn't change, and goes on when it did.
    #[test]
    fn page_test_stops_when_the_page_didnt_open() {
        for opens in [false, true] {
            let mut t = PhotoTest::new((Source::Page, Vec::new()));
            let mut all = t.step(1_000);
            let mut now = 1_000;
            let mut shown = 0u8;
            while !t.finished(now) && now < 200_000_000 {
                now += 10_000;
                if t.wants_picture(now) {
                    let after = t.page_check.as_ref().unwrap().before.is_some();
                    // Once open, every picture asked for is a new one (it scrolls).
                    shown = shown.wrapping_add(1);
                    let seed = if opens && after {
                        100 + shown % 100
                    } else {
                        10
                    };
                    t.picture(now, &picture(1600, 900, seed, 0), 1600);
                }
                all.extend(t.step(now));
            }
            assert_eq!(all.contains(&Action::Key(PAGE_DOWN, true)), opens);
            assert_eq!(all.contains(&Action::Key(KEY_W, true)), opens);
            for a in &all {
                if let Action::Key(k, true) = a {
                    assert!(all.contains(&Action::Key(*k, false)), "{k:#x}");
                }
            }
            if !opens {
                assert!(
                    t.report().contains("didn't open the page"),
                    "{}",
                    t.report()
                );
            }
        }
    }

    /// A browser slow to take keys: the warm-up waits for a Page Down that
    /// scrolls, then the trials run; one that never takes keys stops.
    #[test]
    fn page_warm_up_waits_for_a_scroll() {
        for takes_keys_from in [Some(2usize), None] {
            let mut t = PhotoTest::new((Source::Page, Vec::new()));
            let mut all = t.step(1_000);
            let mut now = 1_000;
            let mut downs = 0usize;
            while !t.finished(now) && now < 300_000_000 {
                now += 10_000;
                let acts = t.step(now);
                downs += acts
                    .iter()
                    .filter(|a| **a == Action::Key(PAGE_DOWN, true))
                    .count();
                all.extend(acts);
                if t.wants_picture(now) {
                    let c = t.page_check.as_ref().unwrap();
                    // The page shows once opened; it moves with each Page
                    // Down the browser takes.
                    let taken = match takes_keys_from {
                        Some(k) => downs.saturating_sub(k),
                        None => 0,
                    };
                    let seed = if c.before.is_none() {
                        10
                    } else {
                        100 + taken as u8 * 7
                    };
                    t.picture(now, &picture(1600, 900, seed, 0), 1600);
                }
            }
            let report = t.report();
            match takes_keys_from {
                Some(_) => {
                    assert_eq!(t.page_check.as_ref().unwrap().scrolled, Some(true));
                    assert!(all.contains(&Action::Key(KEY_W, true)));
                    assert!(!report.contains("didn't scroll"), "{report}");
                }
                None => {
                    assert!(!all.contains(&Action::Key(KEY_W, true)));
                    assert!(report.contains("didn't scroll"), "{report}");
                }
            }
            for a in &all {
                if let Action::Key(k, true) = a {
                    assert!(all.contains(&Action::Key(*k, false)), "{k:#x}");
                }
            }
        }
    }

    /// A photo that sharpens is timed; one that stays soft is "never".
    #[test]
    fn scores_against_the_reference() {
        let (w, h) = (64, 32);
        let mut t = PhotoTest::new((Source::Wallpapers, vec![("a".into(), vec![])]));
        let mut now = 0;
        t.step(now);
        let imgs: Vec<(u64, u64, u64)> = t
            .images
            .iter()
            .map(|i| (i.key_at, i.ref_at, i.end_at))
            .collect();
        for (n, &(key, ref_at, end)) in imgs.iter().enumerate() {
            let sharp = picture(w, h, n as u8, 0);
            let soft = picture(w, h, n as u8, 9);
            // Soft at first; sharp 300 ms in, except the second photo.
            t.picture(key + 50_000, &soft, w);
            if n != 1 {
                t.picture(key + 300_000, &sharp, w);
            }
            t.picture(ref_at + REFERENCE_SETTLE_US + 10_000, &sharp, w);
            now = end;
            t.step(now);
        }
        let r = t.report();
        assert!(r.contains("5 of 6 sharp, after p50 300 ms"), "{r}");
        assert!(r.contains("never sharp 1"), "{r}");
    }
}
