//! Locking the host's send timing to the viewer's screen (v20, `Pace`).
//!
//! On a fixed-refresh screen a frame is shown at the first refresh after
//! it's ready. If frames come ready just around a refresh, network and
//! decode jitter put some before it and some after: those are shown a
//! refresh late, and motion stutters even at an even frame rate. The viewer
//! measures its exact refresh period and where in it frames come ready
//! (`margin`: from ready to on screen), and asks the host to shift its
//! sending so they come ready a safe margin before a refresh: enough for
//! the jitter it sees, no more (each µs of margin is a µs of delay).
//!
//! The host's half: its send grid at a lowered rate (frames several of the
//! viewer's refreshes apart) uses the viewer's exact period, and moves by
//! the shifts it's sent.

/// The viewer's half: fed refresh times and frame landings, it says once a
/// second what to tell the host.
pub struct PhaseLock {
    /// First refresh seen (count, µs) for the period.
    first: Option<(u32, u64)>,
    period_ns: u32,
    /// What the screen says its period is (ns): a measurement far from it
    /// is wrong and ignored (m5-test53: half the real period was measured
    /// on QUIETPC22's 165 Hz screen, and the viewer stopped).
    nominal_ns: u32,
    /// This second's landings: circular sums of the margin's phase.
    sum_sin: f64,
    sum_cos: f64,
    n: u32,
    next_advice_us: u64,
    sent_period: u32,
}

/// The least margin asked for (µs): the present call and composition.
pub const MIN_MARGIN_US: f64 = 1_500.0;
/// Shifts smaller than this aren't sent (µs).
pub const DEAD_BAND_US: f64 = 250.0;

impl PhaseLock {
    pub fn new(screen_hz: u32) -> Self {
        Self {
            first: None,
            period_ns: 1_000_000_000 / screen_hz.max(1),
            nominal_ns: 1_000_000_000 / screen_hz.max(1),
            sum_sin: 0.0,
            sum_cos: 0.0,
            n: 0,
            next_advice_us: 0,
            sent_period: 0,
        }
    }

    /// The screen's refresh period (ns), measured once refreshes are seen.
    pub fn period_ns(&self) -> u32 {
        self.period_ns
    }

    /// A refresh: the system's refresh count and its time (µs).
    pub fn refresh(&mut self, count: u32, at_us: u64) {
        match self.first {
            None => self.first = Some((count, at_us)),
            Some((c0, t0)) => {
                let refreshes = count.wrapping_sub(c0) as u64;
                // Over at least a second: µs timestamps, ns precision.
                if refreshes >= 30 && at_us > t0 && at_us - t0 >= 1_000_000 {
                    let p = (at_us - t0) * 1_000 / refreshes;
                    let n = self.nominal_ns as u64;
                    // Within 2 % (m5-test55: 182 Hz measured on 165 Hz
                    // slipped inside 10 %).
                    if p.abs_diff(n) <= n / 50 {
                        self.period_ns = p as u32;
                    }
                }
            }
        }
    }

    /// A frame was ready at `submit_us` and reached the screen at `shown_us`.
    pub fn landed(&mut self, submit_us: u64, shown_us: u64) {
        if shown_us < submit_us {
            return;
        }
        let p = self.period_ns as f64 / 1_000.0;
        let m = (shown_us - submit_us) as f64 % p;
        let a = m / p * std::f64::consts::TAU;
        self.sum_sin += a.sin();
        self.sum_cos += a.cos();
        self.n += 1;
    }

    /// Once a second: `(period_ns, shift_us)` for the host, if there's
    /// anything to say. A negative shift: send earlier.
    pub fn advise(&mut self, now_us: u64) -> Option<(u32, i32)> {
        if now_us < self.next_advice_us {
            return None;
        }
        self.next_advice_us = now_us + 1_000_000;
        let (s, c, n) = (self.sum_sin, self.sum_cos, self.n);
        self.sum_sin = 0.0;
        self.sum_cos = 0.0;
        self.n = 0;
        let period_changed = self.period_ns.abs_diff(self.sent_period) > 2_000;
        let shift = if n >= 20 {
            margin_shift(s, c, n, self.period_ns as f64 / 1_000.0)
        } else {
            0
        };
        if shift == 0 && !period_changed {
            return None;
        }
        self.sent_period = self.period_ns;
        Some((self.period_ns, shift))
    }
}

/// From the circular sums of margins over a refresh period `p` (µs): the
/// shift that brings the typical margin to the target (half the error, so
/// it settles rather than swings).
fn margin_shift(sum_sin: f64, sum_cos: f64, n: u32, p: f64) -> i32 {
    let (s, c) = (sum_sin / n as f64, sum_cos / n as f64);
    let r = (s * s + c * c).sqrt().clamp(1e-6, 1.0);
    let tau = std::f64::consts::TAU;
    let mean = (s.atan2(c).rem_euclid(tau)) / tau * p;
    // Circular spread, µs.
    let sd = (-2.0 * r.ln()).sqrt() / tau * p;
    // Never a panic, whatever the period (`clamp` panics if min > max).
    let target = (3.0 * sd + 1_000.0)
        .min(p / 2.0)
        .max(MIN_MARGIN_US.min(p / 2.0));
    // More margin wanted = ready earlier = send earlier.
    let mut e = target - mean;
    if e > p / 2.0 {
        e -= p;
    } else if e < -p / 2.0 {
        e += p;
    }
    if e.abs() < DEAD_BAND_US {
        return 0;
    }
    (-e / 2.0) as i32
}

/// The host's half: the gap between frames sent at `hz` on a grid of the
/// viewer's refreshes (`period_ns`): a whole number of refreshes.
pub fn grid_gap_us(hz: u32, period_ns: u32) -> u64 {
    let hz = hz.max(1) as u64;
    if period_ns == 0 {
        return 1_000_000 / hz;
    }
    let k = ((1_000_000_000 + period_ns as u64 * hz / 2) / (period_ns as u64 * hz)).max(1);
    k * period_ns as u64 / 1_000
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(pl: &mut PhaseLock, p_us: u64, margin: impl Fn(u64) -> u64) {
        for i in 0..100 {
            let shown = 10_000_000 + i * p_us * 3;
            pl.landed(shown - margin(i), shown);
        }
    }

    #[test]
    fn measures_the_period() {
        let mut pl = PhaseLock::new(165);
        pl.refresh(100, 1_000_000);
        // 330 refreshes of 6.0606 ms.
        pl.refresh(430, 1_000_000 + 2_000_000);
        assert!((pl.period_ns() as i64 - 6_060_606).abs() < 1_000);
    }

    #[test]
    fn frames_just_before_a_refresh_move_earlier() {
        let mut pl = PhaseLock::new(165);
        feed(&mut pl, 6_061, |i| 200 + (i % 3) * 100);
        let (_, shift) = pl.advise(0).unwrap();
        assert!(shift < -400, "{shift}");
    }

    #[test]
    fn frames_just_after_a_refresh_catch_it() {
        // Margin near a whole period: ready just after a refresh, waiting
        // almost all of the next. A little earlier catches that refresh
        // (a whole refresh less delay).
        let mut pl = PhaseLock::new(60);
        feed(&mut pl, 16_667, |i| 16_000 + (i % 3) * 100);
        let (_, shift) = pl.advise(0).unwrap();
        assert!((-1_500..-700).contains(&shift), "{shift}");
    }

    #[test]
    fn settled_frames_ask_nothing() {
        let mut pl = PhaseLock::new(60);
        pl.sent_period = pl.period_ns();
        feed(&mut pl, 16_667, |_| 1_500);
        assert_eq!(pl.advise(0), None);
    }

    #[test]
    fn a_wrong_measurement_is_ignored() {
        let mut pl = PhaseLock::new(165);
        pl.refresh(0, 1_000_000);
        // Twice as many refreshes as the time allows (m5-test53).
        pl.refresh(660, 3_000_000);
        assert!((pl.period_ns() as i64 - 6_060_606).abs() < 10);
        // 182 Hz on a 165 Hz screen (m5-test55).
        let mut pl = PhaseLock::new(165);
        pl.refresh(0, 1_000_000);
        pl.refresh(364, 3_000_000);
        assert!((pl.period_ns() as i64 - 6_060_606).abs() < 10);
    }

    #[test]
    fn any_period_gives_an_answer() {
        for p in [500.0, 2_969.0, 3_000.0, 6_061.0, 16_667.0, 50_000.0] {
            for m in [0.0, 100.0, 1_400.0, 2_900.0] {
                let a = m / p * std::f64::consts::TAU;
                let _ = margin_shift(a.sin() * 30.0, a.cos() * 30.0, 30, p);
            }
        }
    }

    #[test]
    fn grid_is_whole_refreshes() {
        // 55 fps on a 165 Hz screen: three refreshes.
        assert_eq!(grid_gap_us(55, 6_060_606), 18_181);
        assert_eq!(grid_gap_us(60, 16_666_667), 16_666);
        assert_eq!(grid_gap_us(30, 16_666_667), 33_333);
        assert_eq!(grid_gap_us(60, 0), 16_666);
    }
}
