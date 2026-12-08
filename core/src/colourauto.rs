//! Auto colour (a trial, 8 Dec): full colour (4:4:4, the sharpest text)
//! while the link has room, 4:2:0 while rate control (M5) holds the video
//! well down, so a squeezed link spends its bits on the picture rather than
//! on colour detail. On the viewer, beside rate control; both apps use it.
//!
//! LATER: by what's on the screen too (4:2:0 for motion, 4:4:4 for text),
//! which needs the host's view of it.

/// A limit below this: 4:2:0 (bits/s).
pub const SQUEEZED_BPS: u32 = 30_000_000;
/// No limit, or one at least this, for [`ROOM_FOR_US`]: back to 4:4:4.
pub const ROOMY_BPS: u32 = 60_000_000;
pub const ROOM_FOR_US: u64 = 15_000_000;
/// Each choice holds at least this long: a switch costs a new picture.
pub const MIN_HOLD_US: u64 = 10_000_000;

#[derive(Debug, Clone, Copy)]
pub struct ColourAuto {
    full: bool,
    since_us: u64,
    roomy_since_us: Option<u64>,
    pub switches: u32,
}

impl ColourAuto {
    /// Starts in full colour.
    pub fn new(now_us: u64) -> Self {
        Self {
            full: true,
            since_us: now_us,
            roomy_since_us: None,
            switches: 0,
        }
    }

    pub fn full_colour(&self) -> bool {
        self.full
    }

    /// Each rate control tick with its limit (bits/s, 0: none). Returns
    /// the new choice (true: 4:4:4) when it changes.
    pub fn tick(&mut self, now_us: u64, limit_bps: u32) -> Option<bool> {
        let squeezed = limit_bps != 0 && limit_bps < SQUEEZED_BPS;
        let roomy = limit_bps == 0 || limit_bps >= ROOMY_BPS;
        if roomy {
            self.roomy_since_us.get_or_insert(now_us);
        } else {
            self.roomy_since_us = None;
        }
        if now_us.saturating_sub(self.since_us) < MIN_HOLD_US {
            return None;
        }
        let want = if self.full {
            !squeezed
        } else {
            self.roomy_since_us
                .is_some_and(|t| now_us.saturating_sub(t) >= ROOM_FOR_US)
        };
        if want == self.full {
            return None;
        }
        self.full = want;
        self.since_us = now_us;
        self.switches += 1;
        Some(want)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_colour_until_squeezed_then_back_after_room() {
        let s = 1_000_000;
        let mut c = ColourAuto::new(0);
        assert!(c.full_colour());
        // No limit, or a mild one: stays full.
        assert_eq!(c.tick(11 * s, 0), None);
        assert_eq!(c.tick(12 * s, 45_000_000), None);
        // Squeezed: 4:2:0.
        assert_eq!(c.tick(13 * s, 20_000_000), Some(false));
        // Room again, but held at least 10 s, and room for 15 s.
        assert_eq!(c.tick(14 * s, 0), None);
        assert_eq!(c.tick(28 * s, 0), None);
        assert_eq!(c.tick(29 * s, 0), Some(true));
        assert_eq!(c.switches, 2);
        // Squeezed again straight away: held for 10 s first.
        assert_eq!(c.tick(30 * s, 10_000_000), None);
        assert_eq!(c.tick(39 * s, 10_000_000), Some(false));
        // A middling limit doesn't count as room.
        assert_eq!(c.tick(60 * s, 45_000_000), None);
        assert_eq!(c.tick(80 * s, 45_000_000), None);
    }
}
