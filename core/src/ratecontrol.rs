//! Video rate control (M5, SPEC §6b "Congestion and bitrate control"),
//! on the viewer: delay-based, like WebRTC's GCC, so the bitrate backs off
//! as soon as a queue starts to build, before anything is lost.
//!
//! Every [`TICK_US`] the viewer gives it the average *first-packet*
//! network time of the frames that arrived (a big frame doesn't stretch
//! it; a queue does), how much was lost or late so far, and how fast video
//! actually arrived. Against a quiet baseline (the lowest tick average of
//! the last 10 s):
//! - more than [`CONGESTED_US`] over for two ticks, or a loss, while the
//!   stream is using the link: **back off** to 85 % of the limit (of what
//!   arrived, if there was none), and hold for [`HOLD_US`];
//! - more than [`WORRIED_US`] over: hold;
//! - otherwise **ramp up** 5 % a tick (about doubling in 1.5 s) until it
//!   stops limiting anything, and then no limit at all (the host's own
//!   setting applies).
//!
//! On a good link it never limits. It acts on a weak or busy one: the far
//! end of the house, a download, a file copy.

/// How often the controller runs (µs).
pub const TICK_US: u64 = 100_000;
/// Average first-packet time this far over the baseline: back off (µs).
pub const CONGESTED_US: u32 = 15_000;
/// This far over: hold (µs).
pub const WORRIED_US: u32 = 6_000;
/// Ticks in a row over [`CONGESTED_US`] that count as congestion (2 until
/// m5-test135). A big photo's own frame queues the next ones for a tick or
/// two: at 2, QUIETPC's detailed photos backed off once a flick and the
/// limit made the still picture coarse (41 dB); at 4, none, all sharp.
const CONGESTED_TICKS: u32 = 4;
/// After backing off, no ramp-up for this long (µs).
pub const HOLD_US: u64 = 500_000;
/// A limit the stream isn't using still rises after this long calm (µs)...
pub const IDLE_CALM_US: u64 = 3_000_000;
/// ...by 5 % this often (µs): from 20 Mbps to no limit in about 25 s.
pub const IDLE_STEP_US: u64 = 500_000;
/// With no limit, the stream counts as using the link from twice this
/// (bits/s); with one, from half of it.
pub const BUSY_NO_LIMIT_BPS: f64 = 20e6;
/// Never below this: text and fine detail go soft (bits/s).
pub const MIN_BPS: f64 = 8e6;
/// At or above this it's no limit (bits/s).
pub const MAX_BPS: f64 = 200e6;
/// Ticks of arrival rate kept for [`VideoRateControl::peak_s`] (30 s).
const PEAK_TICKS: usize = 300;

/// A still picture's quality frame at the full QP 16 when the last one
/// would take at most `send_ms` to arrive at `limit_bps`; otherwise
/// [`still_qp`] (setting `sharpsend`, m5-test144; `None`: always
/// [`still_qp`]). On QUIETPC (2026-12-11) a Wi-Fi blip's limit kept every
/// photo at QP 20 (41 dB, short of sharp) for a whole trial, though a
/// 2 MB copy at 30 Mbps arrives in ~0.5 s.
pub fn still_qp_timed(limit_bps: i64, last_bytes: u64, send_ms: Option<u32>) -> u32 {
    match send_ms {
        Some(ms) if limit_bps > 0 && last_bytes > 0 => {
            if last_bytes as f64 * 8.0 / limit_bps as f64 * 1000.0 <= ms as f64 {
                16
            } else {
                still_qp(limit_bps)
            }
        }
        _ => still_qp(limit_bps),
    }
}

/// The QP of a still picture's quality frame (a correction of the picture
/// the viewer has, encoded once the screen stops changing) for a link of
/// `limit_bps` (0: no limit): near photo quality where there's room,
/// coarser on a squeezed link so the one frame doesn't take long to arrive.
/// QUIETPC22, a grainy 2560x1440 test picture, PSNR against the original:
/// 4:4:4 keyframe at QP 20 2241 KB / 36.9 dB, correction at QP 18
/// 1920 KB / 37.2 dB; 4:2:0 1450 KB / 40.2 dB and 1098 KB / 40.4 dB.
/// Both hosts use it (the Mac's encoder as a QP cap).
pub fn still_qp(limit_bps: i64) -> u32 {
    match limit_bps {
        0 => 16,
        l if l >= 60_000_000 => 16,
        l if l >= 20_000_000 => 20,
        _ => 24,
    }
}

#[derive(Debug, Default)]
pub struct VideoRateControl {
    /// The limit (bits/s), or `None`: no limit.
    target: Option<f64>,
    base: u32,
    base_since: u64,
    last_bad: u64,
    hold_until: u64,
    /// Since when nothing worried it (µs), and the last idle rise.
    calm_since: u64,
    idle_up_at: u64,
    /// Ticks in a row over [`CONGESTED_US`].
    congested_ticks: u32,
    last_sent: Option<Option<u32>>,
    last_sent_at: u64,
    pub backoffs: u32,
    pub lowest_bps: u32,
    /// Ticks over [`CONGESTED_US`] in a row that count as congestion
    /// (0: [`CONGESTED_TICKS`]). A trial (`TUNE_RATE_TICKS`).
    pub need_ticks: u32,
    /// Setting `ratepeak` (m5-test144; seconds, `None`/0 off): backing
    /// off from no limit starts from the most that arrived in a tick over
    /// this long, not the last tick's. A photo test's still screen
    /// trickled ~15 Mbps when a Wi-Fi blip came, and the limit fell to
    /// 12.5 Mbps on a link that had carried 100+.
    pub peak_s: Option<u32>,
    /// Setting `rateclimb` (m5-test144; ms, `None` off): a limit the
    /// stream isn't using rises 5 % every tick after this long calm,
    /// instead of every [`IDLE_STEP_US`] after [`IDLE_CALM_US`] (12.5 ->
    /// 60 Mbps took 16-20 s, photos coarse meanwhile).
    pub climb_calm_ms: Option<u32>,
    peaks: PeakRing,
}

/// The arrival rate of the last [`PEAK_TICKS`] ticks (no allocation).
#[derive(Debug)]
struct PeakRing {
    bps: [f32; PEAK_TICKS],
    next: usize,
}

impl Default for PeakRing {
    fn default() -> Self {
        Self {
            bps: [0.0; PEAK_TICKS],
            next: 0,
        }
    }
}

impl PeakRing {
    fn push(&mut self, bps: f64) {
        self.bps[self.next % PEAK_TICKS] = bps as f32;
        self.next += 1;
    }
    /// The most in the last `ticks`.
    fn max(&self, ticks: usize) -> f64 {
        let n = ticks.min(PEAK_TICKS).min(self.next);
        (1..=n)
            .map(|i| self.bps[(self.next - i) % PEAK_TICKS] as f64)
            .fold(0.0, f64::max)
    }
}

impl VideoRateControl {
    /// One tick: `delay_us` is the average first-packet network time of the
    /// frames since the last tick (`None` if none came), `bad` the frames
    /// lost plus late packets so far, `received_bps` how fast video arrived
    /// over the tick. Returns the limit to send to the host when it changed
    /// (`Some(0)`: no limit), or `None` (nothing to send).
    pub fn tick(
        &mut self,
        now_us: u64,
        delay_us: Option<u32>,
        bad: u64,
        received_bps: f64,
    ) -> Option<u32> {
        let lost = bad > self.last_bad;
        self.last_bad = bad;
        self.peaks.push(received_bps);
        let Some(d) = delay_us else {
            return self.report(now_us);
        };
        if self.base == 0 || d < self.base || now_us.saturating_sub(self.base_since) > 10_000_000 {
            self.base = d.max(1);
            self.base_since = now_us;
        }
        let over = d.saturating_sub(self.base);
        // Only a stream that's using the link can be what congests it: a
        // spike while a still picture trickles out is Wi-Fi jitter, and
        // backing off then only spoils the next picture (QUIETPC, m5-test21:
        // 10 backoffs to the 8 Mbps floor on a wired PC and a clean 6 GHz
        // link, photos blocky). And a rise must last [`CONGESTED_TICKS`] ticks.
        let busy = received_bps >= self.target.unwrap_or(BUSY_NO_LIMIT_BPS) * 0.5;
        self.congested_ticks = if over > CONGESTED_US {
            self.congested_ticks + 1
        } else {
            0
        };
        // Not again within the hold: the queue it saw needs a moment to drain.
        let need = if self.need_ticks == 0 {
            CONGESTED_TICKS
        } else {
            self.need_ticks
        };
        if busy && now_us >= self.hold_until && (lost || self.congested_ticks >= need) {
            // From the limit itself, not from what happened to arrive.
            let from_none = match self.peak_s {
                Some(s) if s > 0 => self
                    .peaks
                    .max((s as u64 * 1_000_000 / TICK_US) as usize)
                    .max(received_bps),
                _ => received_bps,
            };
            let t = match self.target {
                Some(t) => t * 0.85,
                None => from_none * 0.85,
            }
            .max(MIN_BPS);
            self.congested_ticks = 0;
            self.target = Some(t);
            self.hold_until = now_us + HOLD_US;
            self.calm_since = now_us;
            self.backoffs += 1;
            let t = t as u32;
            if self.lowest_bps == 0 || t < self.lowest_bps {
                self.lowest_bps = t;
            }
        } else if over > WORRIED_US {
            self.calm_since = now_us;
        } else if now_us >= self.hold_until {
            // Raise a limit quickly while it's being used (the encoder near
            // it). One that isn't (a still screen, a quiet game) rises too,
            // but slowly and only after a calm spell: m5-test12 sat at a
            // 22.8 Mbps limit for 100 s after the weak link had gone, the
            // host held at the viewer's refresh, because a 60 fps pool table
            // used too little of it to count. Past the top, no limit.
            if let Some(t) = self.target {
                let used = received_bps >= t * 0.5;
                let (calm, step) = match self.climb_calm_ms {
                    Some(ms) => (ms as u64 * 1000, 0),
                    None => (IDLE_CALM_US, IDLE_STEP_US),
                };
                let idle_ok = now_us.saturating_sub(self.calm_since) >= calm
                    && now_us.saturating_sub(self.idle_up_at) >= step;
                if used || idle_ok {
                    if !used {
                        self.idle_up_at = now_us;
                    }
                    let up = t * 1.05;
                    self.target = (up < MAX_BPS).then_some(up);
                }
            }
        }
        self.report(now_us)
    }

    /// The current limit (bits/s, 0 = none).
    pub fn limit(&self) -> u32 {
        self.target.map_or(0, |t| t as u32)
    }

    /// What to send: a change of 3 % or more, or the same again each
    /// second (a lost message mustn't leave the host stuck).
    fn report(&mut self, now_us: u64) -> Option<u32> {
        let now = self.target.map(|t| t as u32);
        let changed = match self.last_sent {
            None => now.is_some(),
            Some(prev) => match (prev, now) {
                (Some(a), Some(b)) => (a as f64 - b as f64).abs() >= a as f64 * 0.03,
                (a, b) => a != b,
            },
        };
        let refresh =
            self.last_sent.is_some() && now_us.saturating_sub(self.last_sent_at) >= 1_000_000;
        if changed || refresh {
            self.last_sent = Some(now);
            self.last_sent_at = now_us;
            Some(now.unwrap_or(0))
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// QUIETPC's photo test, 2026-12-11: photos had arrived at 100+ Mbps,
    /// the screen then still (~15 Mbps a tick), and a Wi-Fi blip of half
    /// a second. Before: the limit fell to 12.5 Mbps and stayed under
    /// 60 Mbps for 9.5 s here (16 s or more there, with more blips). With
    /// `ratepeak` and `rateclimb`: a cut from
    /// the peak, and back past 60 Mbps within a few seconds.
    #[test]
    fn a_blip_on_a_still_screen_is_trimmed_not_collapsed() {
        fn blip(c: &mut VideoRateControl) -> (u32, u64) {
            // 5 s: a photo burst (120 Mbps) now and then, else a trickle.
            run(
                c,
                0,
                50,
                |_| 3_000,
                |i, _| if i % 25 < 2 { 120e6 } else { 15e6 },
                |_| 0,
            );
            // The blip: 5 ticks 30 ms over, while 15 Mbps trickles.
            run(c, 50, 5, |_| 33_000, |_, _| 15e6, |_| 0);
            let lowest = c.lowest_bps;
            // Calm again; how long until the limit is past 60 Mbps.
            let mut t = 55;
            while c.limit() != 0 && c.limit() < 60_000_000 && t < 55 + 600 {
                run(c, t, 1, |_| 3_000, |_, _| 15e6, |_| 0);
                t += 1;
            }
            (lowest, (t - 55) * TICK_US / 1000)
        }
        let (low, ms) = blip(&mut VideoRateControl::default());
        assert!(low < 14_000_000, "{low}");
        assert!(ms > 8_000, "{ms}"); // 9.5 s here: one blip; QUIETPC had more
        let mut c = VideoRateControl {
            peak_s: Some(5),
            climb_calm_ms: Some(1000),
            ..Default::default()
        };
        let (low, ms) = blip(&mut c);
        assert!(low > 100_000_000, "{low}");
        assert!(ms < 3_000, "{ms}");
    }

    #[test]
    fn sharp_copy_by_send_time() {
        // 2 MB at 30 Mbps: ~530 ms.
        assert_eq!(still_qp_timed(30_000_000, 2_000_000, None), 20);
        assert_eq!(still_qp_timed(30_000_000, 2_000_000, Some(600)), 16);
        assert_eq!(still_qp_timed(30_000_000, 2_000_000, Some(300)), 20);
        assert_eq!(still_qp_timed(0, 2_000_000, Some(300)), 16);
    }

    #[test]
    fn still_qp_coarser_on_a_squeezed_link() {
        assert_eq!(still_qp(0), 16);
        assert_eq!(still_qp(80_000_000), 16);
        assert_eq!(still_qp(40_000_000), 20);
        assert_eq!(still_qp(10_000_000), 24);
    }

    /// Runs `ticks` ticks; `delay(i)` and `rate(i, limit)` give each tick's
    /// first-packet time and what arrived under the current limit.
    fn run(
        c: &mut VideoRateControl,
        start: u64,
        ticks: u64,
        delay: impl Fn(u64) -> u32,
        rate: impl Fn(u64, u32) -> f64,
        bad: impl Fn(u64) -> u64,
    ) -> Vec<u32> {
        let mut sent = Vec::new();
        for i in 0..ticks {
            let now = (start + i) * TICK_US;
            if let Some(b) = c.tick(now, Some(delay(i)), bad(i), rate(i, c.limit())) {
                sent.push(b);
            }
        }
        sent
    }

    #[test]
    fn a_good_link_is_never_limited() {
        let mut c = VideoRateControl::default();
        // 3–4 ms first-packet times with jitter, 45 Mbps arriving.
        let sent = run(
            &mut c,
            0,
            300,
            |i| 3_000 + (i % 7) as u32 * 150,
            |_, _| 45e6,
            |_| 0,
        );
        assert!(sent.is_empty(), "{sent:?}");
        assert_eq!((c.limit(), c.backoffs), (0, 0));
    }

    #[test]
    fn a_lone_wifi_spike_doesnt_back_off() {
        let mut c = VideoRateControl::default();
        // One tick's average 10 ms over (a 40 ms spike among 10 frames).
        let sent = run(
            &mut c,
            0,
            100,
            |i| if i == 50 { 13_000 } else { 3_000 },
            |_, _| 45e6,
            |_| 0,
        );
        assert!(sent.is_empty(), "{sent:?}");
    }

    #[test]
    fn a_queue_backs_off_at_once_and_recovers_after() {
        let mut c = VideoRateControl::default();
        run(&mut c, 0, 50, |_| 3_000, |_, _| 45e6, |_| 0);
        // The link drops to 20 Mbps: delay climbs while more is sent.
        let sent = run(
            &mut c,
            50,
            5,
            |i| 3_000 + 10_000 * (i as u32 + 1),
            |_, _| 20e6,
            |_| 0,
        );
        assert_eq!(sent[0], 17_000_000, "85 % of what arrived: {sent:?}");
        assert_eq!(c.limit(), 17_000_000);
        // Now within its means the queue drains; once calm it climbs back
        // until it no longer limits anything: it rises while used, so it
        // settles at about twice what the stream uses (90 against 45 Mbps:
        // above the host's own cap, so in effect no limit).
        let sent = run(
            &mut c,
            55,
            300,
            |_| 3_000,
            |_, limit| (limit as f64).clamp(1.0, 45e6),
            |_| 0,
        );
        let last = *sent.last().unwrap();
        assert!(last == 0 || last >= 85_000_000, "{sent:?}");
        assert!(c.backoffs >= 1 && c.lowest_bps == 17_000_000);
    }

    /// m5-test12: after the weak link, a quiet picture using a third of the
    /// limit. It must still come off, slowly.
    #[test]
    fn an_unused_limit_still_goes_once_calm() {
        let mut c = VideoRateControl::default();
        run(&mut c, 0, 50, |_| 3_000, |_, _| 45e6, |_| 0);
        run(
            &mut c,
            50,
            CONGESTED_TICKS as u64,
            |_| 30_000,
            |_, _| 24e6,
            |_| 0,
        );
        assert_eq!(c.limit(), 20_400_000);
        // 7 Mbps used: not "used", but calm. Nothing for the first 3 s...
        run(&mut c, 54, 30, |_| 3_000, |_, _| 7e6, |_| 0);
        assert!(c.limit() <= 21_500_000, "{}", c.limit());
        // ...then 5 % every 0.5 s: no limit within about 30 s more.
        run(&mut c, 84, 300, |_| 3_000, |_, _| 7e6, |_| 0);
        assert_eq!(c.limit(), 0);
    }

    /// m5-test21: Wi-Fi spikes while a still picture trickles out must
    /// not limit anything.
    #[test]
    fn spikes_on_an_idle_stream_dont_back_off() {
        let mut c = VideoRateControl::default();
        let sent = run(
            &mut c,
            0,
            300,
            |i| if i % 10 < 3 { 55_000 } else { 3_000 },
            |_, _| 3e6,
            |i| i / 50,
        );
        assert!(sent.is_empty(), "{sent:?}");
        assert_eq!((c.limit(), c.backoffs), (0, 0));
    }

    /// The rateticks trial: a big photo's own queue (300 ms over) is let
    /// through at 4 ticks; a lasting rise still backs off.
    #[test]
    fn rateticks_lets_a_photo_burst_through() {
        let mut rc = VideoRateControl {
            need_ticks: 4,
            ..Default::default()
        };
        let mut t = 0;
        let mut step = |rc: &mut VideoRateControl, d: u32| {
            t += TICK_US;
            rc.tick(t, Some(d), 0, 150e6);
        };
        for _ in 0..10 {
            step(&mut rc, 2_000);
        }
        for _ in 0..3 {
            step(&mut rc, 40_000);
        }
        step(&mut rc, 2_000);
        assert_eq!(rc.backoffs, 0);
        for _ in 0..4 {
            step(&mut rc, 40_000);
        }
        assert_eq!(rc.backoffs, 1);
    }

    /// A few ticks over aren't congestion (a big frame's own queue);
    /// [`CONGESTED_TICKS`] are.
    #[test]
    fn one_tick_over_is_not_enough() {
        let mut c = VideoRateControl::default();
        run(&mut c, 0, 20, |_| 3_000, |_, _| 45e6, |_| 0);
        run(
            &mut c,
            20,
            CONGESTED_TICKS as u64 - 1,
            |_| 30_000,
            |_, _| 45e6,
            |_| 0,
        );
        assert_eq!(c.limit(), 0);
        run(&mut c, 23, 1, |_| 30_000, |_, _| 45e6, |_| 0);
        assert_eq!(c.limit(), 38_250_000);
    }

    /// From the limit, not from the trickle that arrived.
    #[test]
    fn backs_off_from_the_limit() {
        let mut c = VideoRateControl::default();
        run(&mut c, 0, 20, |_| 3_000, |_, _| 45e6, |_| 0);
        run(
            &mut c,
            20,
            CONGESTED_TICKS as u64,
            |_| 30_000,
            |_, _| 40e6,
            |_| 0,
        );
        assert_eq!(c.limit(), 34_000_000);
        // Busy at 25 Mbps (over half the limit): 85 % of the limit, not
        // of 25.
        run(&mut c, 24, 10, |_| 3_000, |_, _| 25e6, |_| 0);
        let before = c.limit() as f64;
        run(
            &mut c,
            40,
            CONGESTED_TICKS as u64,
            |_| 40_000,
            |_, _| 25e6,
            |_| 0,
        );
        assert!(
            (c.limit() as f64 - before * 0.85).abs() <= 2.0,
            "{} {before}",
            c.limit()
        );
    }

    #[test]
    fn a_loss_backs_off_and_it_never_goes_below_the_floor() {
        let mut c = VideoRateControl::default();
        run(&mut c, 0, 10, |_| 3_000, |_, _| 45e6, |_| 0);
        // Losses while the stream uses the link: down by 15 % a time (one
        // each hold) to the floor, never below.
        run(&mut c, 10, 80, |_| 3_000, |_, _| 45e6, |i| i);
        assert_eq!(c.limit(), MIN_BPS as u32);
    }

    #[test]
    fn the_same_limit_is_resent_each_second() {
        let mut c = VideoRateControl::default();
        run(&mut c, 0, 10, |_| 3_000, |_, _| 45e6, |_| 0);
        run(
            &mut c,
            10,
            CONGESTED_TICKS as u64,
            |_| 30_000,
            |_, _| 30e6,
            |_| 0,
        );
        // Held by a worried delay: no change, but a resend every second.
        let sent = run(&mut c, 14, 30, |_| 7_000 + 3_000, |_, _| 25e6, |_| 0);
        assert!((2..=4).contains(&sent.len()), "{sent:?}");
        assert!(sent.iter().all(|&b| b == 25_500_000), "{sent:?}");
    }
}
