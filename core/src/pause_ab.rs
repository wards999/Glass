//! Wi-Fi pauses compared within one session (the viewer's "Compare both"):
//! waiting them out (`Reassembler::set_wait_out_pauses`) switches off and
//! on every [`HALF_US`], and each way's share of the session is counted
//! apart. Wi-Fi changes from one day (or minute) to the next, so two
//! sessions, one each way, compare the Wi-Fi as much as the setting
//! (7 Dec: the "off" session had the worse Wi-Fi and a file copy); halves
//! of one session share it.

use crate::packet::ReassemblyStats;

/// How long each way runs before switching.
pub const HALF_US: u64 = 30_000_000;

/// What one way did over its halves.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Arm {
    pub us: u64,
    pub halves: u32,
    pub frames: u64,
    pub lost: u64,
    pub hitches: u64,
    pub hitch_us: u64,
    pub asks: u64,
    pub completed: u64,
    pub waited: u64,
}

impl Arm {
    fn add(&mut self, a: &ReassemblyStats, b: &ReassemblyStats, us: u64) {
        self.us += us;
        self.frames += b.frames.saturating_sub(a.frames);
        self.lost += b.frames_lost.saturating_sub(a.frames_lost);
        self.hitches += b.recoveries.saturating_sub(a.recoveries);
        self.hitch_us += b.recovery_us_total.saturating_sub(a.recovery_us_total);
        self.asks += b.nacks.saturating_sub(a.nacks);
        self.completed += b.asked_completed.saturating_sub(a.asked_completed);
        self.waited += b.pause_waits.saturating_sub(a.pause_waits);
    }
}

/// Alternates the two ways and counts each. Starts giving up quickly.
#[derive(Debug, Clone, Copy)]
pub struct PauseAb {
    start: u64,
    half: u64,
    since: u64,
    at: ReassemblyStats,
    /// [give up quickly, wait them out], finished halves only.
    pub arms: [Arm; 2],
}

impl PauseAb {
    pub fn new(now: u64, s: &ReassemblyStats) -> Self {
        Self {
            start: now,
            half: 0,
            since: now,
            at: *s,
            arms: [Arm::default(); 2],
        }
    }

    /// Whether to wait out pauses now; a finished half is counted first.
    pub fn tick(&mut self, now: u64, s: &ReassemblyStats) -> bool {
        let half = now.saturating_sub(self.start) / HALF_US;
        if half != self.half {
            let arm = &mut self.arms[(self.half % 2) as usize];
            arm.add(&self.at, s, now.saturating_sub(self.since));
            arm.halves += 1;
            self.half = half;
            self.since = now;
            self.at = *s;
        }
        half % 2 == 1
    }

    /// Both ways so far, the running half included.
    pub fn totals(&self, now: u64, s: &ReassemblyStats) -> [Arm; 2] {
        let mut arms = self.arms;
        arms[(self.half % 2) as usize].add(&self.at, s, now.saturating_sub(self.since));
        arms
    }
}

/// The results line, e.g. "Wi-Fi pauses compared (switching every 30 s):
/// give up quickly 4.0 min: …| wait them out 4.0 min: …".
pub fn line(arms: &[Arm; 2]) -> String {
    let way = |name: &str, a: &Arm| {
        let min = a.us as f64 / 60e6;
        let per = |n: u64| {
            if min > 0.0 {
                n as f64 / min
            } else {
                0.0
            }
        };
        let avg = if a.hitches > 0 {
            a.hitch_us as f64 / a.hitches as f64 / 1e3
        } else {
            0.0
        };
        format!(
            "{name} {min:.1} min: {} hitches after a loss ({:.2}/min, avg {avg:.0} ms), {} lost frames ({:.2}/min), {} asks, {} completed after an ask, {} pauses waited out",
            a.hitches,
            per(a.hitches),
            a.lost,
            per(a.lost),
            a.asks,
            a.completed,
            a.waited,
        )
    };
    format!(
        "Wi-Fi pauses compared (switching every {} s): {} | {}",
        HALF_US / 1_000_000,
        way("give up quickly", &arms[0]),
        way("wait them out", &arms[1]),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stats(lost: u64, hitches: u64, hitch_us: u64) -> ReassemblyStats {
        ReassemblyStats {
            frames_lost: lost,
            recoveries: hitches,
            recovery_us_total: hitch_us,
            ..Default::default()
        }
    }

    #[test]
    fn alternates_and_counts_each_way_apart() {
        let t0 = 1_000_000;
        let mut ab = PauseAb::new(t0, &stats(0, 0, 0));
        assert!(
            !ab.tick(t0 + 1, &stats(0, 0, 0)),
            "starts giving up quickly"
        );
        // Two hitches in the first half (quickly).
        assert!(!ab.tick(t0 + HALF_US - 1, &stats(2, 2, 200_000)));
        // Second half (waiting): one more.
        assert!(ab.tick(t0 + HALF_US, &stats(2, 2, 200_000)));
        assert!(ab.tick(t0 + 2 * HALF_US - 1, &stats(3, 3, 250_000)));
        // Third half: quickly again, nothing.
        assert!(!ab.tick(t0 + 2 * HALF_US, &stats(3, 3, 250_000)));
        let now = t0 + 2 * HALF_US + HALF_US / 2;
        let arms = ab.totals(now, &stats(3, 3, 250_000));
        assert_eq!(
            (arms[0].hitches, arms[0].lost, arms[0].hitch_us),
            (2, 2, 200_000)
        );
        assert_eq!(
            (arms[1].hitches, arms[1].lost, arms[1].hitch_us),
            (1, 1, 50_000)
        );
        assert_eq!(arms[0].us, HALF_US + HALF_US / 2, "the running half counts");
        assert_eq!(arms[1].us, HALF_US);
        assert_eq!((ab.arms[0].halves, ab.arms[1].halves), (1, 1));
        let l = line(&arms);
        assert!(l.contains("give up quickly 0.8 min: 2 hitches"), "{l}");
        assert!(
            l.contains("wait them out 0.5 min: 1 hitches after a loss (2.00/min, avg 50 ms)"),
            "{l}"
        );
    }

    #[test]
    fn a_long_gap_between_ticks_lands_in_the_right_way() {
        // No tick for 2.5 halves (a quiet stream): the time until then goes
        // to the way that was running, then the way the clock says.
        let mut ab = PauseAb::new(0, &stats(0, 0, 0));
        assert!(!ab.tick(5 * HALF_US / 2, &stats(1, 1, 10)));
        assert_eq!(ab.arms[0].us, 5 * HALF_US / 2);
        assert_eq!(ab.arms[0].lost, 1);
    }
}
