//! Test sessions started from another machine (v23, ADR 0038).
//!
//! A paired device that may view and control this one can ask it to start
//! a viewer session to a third machine (or back to itself) with given
//! settings: `glass test` on one PC runs every direction between the
//! machines and reads each end's results. Only a viewer session to a host
//! this machine is already paired with, with Glass's own options: nothing
//! else. Off unless the user allows it on this machine ("Allow test
//! sessions started from paired devices").

use crate::protocol::{
    Control, TEST_444, TEST_BUSY, TEST_NOT_ALLOWED, TEST_PRESENT_MASK, TEST_PRESENT_SHIFT,
    TEST_SCORECARD, TEST_SEND_REFRESH, TEST_SOUND_STEADY, TEST_STARTED,
};
use std::collections::VecDeque;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

/// One test session to start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TestPlan {
    /// Names the session in its results ("test 1234").
    pub id: u32,
    /// The host to view.
    pub addr: SocketAddr,
    /// 0: until it ends by itself (a scorecard does after about 35 s).
    pub seconds: u16,
    pub scorecard: bool,
    pub full_colour: bool,
    pub sound_steady: bool,
    /// 0 give up quickly, 1 wait them out, 2 compare both.
    pub pauses: u8,
    /// `MODE_*`, or `None` for the viewer's own choice.
    pub view: Option<u8>,
    /// The Mac viewer's present mode (`TEST_PRESENT_*`, m5-test165).
    pub present: u8,
    /// The viewer asks its host to send at its refresh (m5-test171).
    pub send_refresh: bool,
}

impl TestPlan {
    pub fn to_control(&self) -> Control {
        let ip = match self.addr.ip() {
            IpAddr::V4(v4) => v4.to_ipv6_mapped(),
            IpAddr::V6(v6) => v6,
        };
        Control::TestRequest {
            id: self.id,
            addr: ip.octets(),
            port: self.addr.port(),
            seconds: self.seconds,
            flags: (self.scorecard as u8 * TEST_SCORECARD)
                | (self.full_colour as u8 * TEST_444)
                | (self.sound_steady as u8 * TEST_SOUND_STEADY)
                | ((self.present.min(3) << TEST_PRESENT_SHIFT) & TEST_PRESENT_MASK)
                | (self.send_refresh as u8 * TEST_SEND_REFRESH),
            pauses: self.pauses,
            view: self.view.unwrap_or(255),
        }
    }

    pub fn from_control(c: &Control) -> Option<Self> {
        let Control::TestRequest {
            id,
            addr,
            port,
            seconds,
            flags,
            pauses,
            view,
        } = *c
        else {
            return None;
        };
        let v6 = Ipv6Addr::from(addr);
        let ip = v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4);
        Some(Self {
            id,
            addr: SocketAddr::new(ip, port),
            seconds,
            scorecard: flags & TEST_SCORECARD != 0,
            full_colour: flags & TEST_444 != 0,
            sound_steady: flags & TEST_SOUND_STEADY != 0,
            pauses: pauses.min(2),
            view: (view < crate::protocol::MODE_COUNT).then_some(view),
            present: (flags & TEST_PRESENT_MASK) >> TEST_PRESENT_SHIFT,
            send_refresh: flags & TEST_SEND_REFRESH != 0,
        })
    }

    /// The same session as `glass connect` arguments (the Windows apps
    /// start it that way). The clipboard stays off: a test mustn't offer
    /// what's copied on either machine.
    pub fn connect_args(&self) -> Vec<String> {
        let mut a = vec![
            "connect".to_string(),
            self.addr.to_string(),
            "--windowed".into(),
            "--no-clipboard".into(),
            "--test-id".into(),
            self.id.to_string(),
            "--colour".into(),
            if self.full_colour { "444" } else { "420" }.into(),
            ["--give-up-quickly", "--wait-out-pauses", "--compare-pauses"]
                [self.pauses.min(2) as usize]
                .into(),
        ];
        if self.seconds > 0 {
            a.push("--seconds".into());
            a.push(self.seconds.to_string());
        }
        if self.scorecard {
            a.push("--scorecard".into());
        }
        if self.sound_steady {
            a.push("--sound-steady".into());
        }
        if self.send_refresh {
            a.push("--try".into());
            a.push("send1x=1".into());
        }
        if let Some(v) = self.view {
            a.push("--view".into());
            a.push(["mac", "fit", "space", "larger"][v as usize].into());
        }
        a
    }
}

/// Starts a test session here; returns a `TEST_*` code. Called on the
/// host's listening thread with the requester's name.
pub type TestFn = Box<dyn FnMut(&TestPlan, &str) -> u8 + Send>;

static ALLOWED: AtomicBool = AtomicBool::new(false);
static QUEUE: Mutex<VecDeque<(TestPlan, String)>> = Mutex::new(VecDeque::new());

/// For apps that start the session themselves (the Mac): whether it's
/// allowed here (their setting, kept up to date).
pub fn set_allowed(on: bool) {
    ALLOWED.store(on, Ordering::Relaxed);
}

/// A [`TestFn`] that queues the request for [`take`] when allowed; busy
/// while one is still waiting to be taken.
pub fn queue_handler() -> TestFn {
    Box::new(|plan, from| {
        if !ALLOWED.load(Ordering::Relaxed) {
            return TEST_NOT_ALLOWED;
        }
        let mut q = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        if !q.is_empty() {
            return TEST_BUSY;
        }
        q.push_back((*plan, from.to_string()));
        TEST_STARTED
    })
}

/// Whether test sessions are allowed here, as last set.
pub fn allowed() -> bool {
    ALLOWED.load(Ordering::Relaxed)
}

static SEEN: Mutex<VecDeque<(std::time::Instant, String)>> = Mutex::new(VecDeque::new());

/// Notes a request and its answer for this machine's results, so a
/// refusal can be explained from the machine that asked.
pub fn record(plan: &TestPlan, from: &str, code: u8) {
    let what = match code {
        TEST_STARTED => "started".to_string(),
        TEST_NOT_ALLOWED => format!(
            "refused: not allowed (the setting here reads {})",
            if allowed() { "on" } else { "off" }
        ),
        TEST_BUSY => "refused: busy".to_string(),
        _ => "couldn't start a viewer here".to_string(),
    };
    let mut s = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if s.len() == 5 {
        s.pop_front();
    }
    s.push_back((
        std::time::Instant::now(),
        format!(
            "test {} from {from} (viewing {}): {what}",
            plan.id, plan.addr
        ),
    ));
}

/// The last few requests, newest first, for `results::gather`: empty if none.
pub fn summary() -> String {
    let s = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if s.is_empty() {
        return String::new();
    }
    let mut out = format!(
        "===== test requests (ADR 0038) =====\nallowed here now: {}\n",
        if allowed() { "yes" } else { "no" }
    );
    for (t, line) in s.iter().rev() {
        out += &format!("  {} s ago: {line}\n", t.elapsed().as_secs());
    }
    out + "\n"
}

/// The next queued request and who asked, if any.
pub fn take() -> Option<(TestPlan, String)> {
    QUEUE.lock().unwrap_or_else(|e| e.into_inner()).pop_front()
}

/// What a `TEST_*` code means, for the requester.
pub fn reply_text(code: u8) -> &'static str {
    match code {
        TEST_STARTED => "started",
        TEST_NOT_ALLOWED => "test sessions aren't allowed there (Settings: Allow test sessions started from paired devices)",
        TEST_BUSY => "a test session is already starting there",
        _ => "it couldn't start a viewer there (is someone signed in, and Glass up to date?)",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_round_trips_and_makes_connect_args() {
        let p = TestPlan {
            id: 7,
            addr: "192.168.4.25:47800".parse().unwrap(),
            seconds: 0,
            scorecard: true,
            full_colour: false,
            sound_steady: true,
            pauses: 2,
            view: Some(crate::protocol::MODE_FIT),
            present: 2,
            send_refresh: true,
        };
        assert_eq!(TestPlan::from_control(&p.to_control()), Some(p));
        let a = p.connect_args().join(" ");
        assert_eq!(
            a,
            "connect 192.168.4.25:47800 --windowed --no-clipboard --test-id 7 --colour 420 --compare-pauses --scorecard --sound-steady --try send1x=1 --view fit"
        );
        let v6 = TestPlan {
            addr: "[fe80::1]:47800".parse().unwrap(),
            view: None,
            ..p
        };
        assert_eq!(TestPlan::from_control(&v6.to_control()), Some(v6));
    }

    #[test]
    fn queue_is_off_until_allowed_and_busy_while_waiting() {
        let p = TestPlan {
            id: 1,
            addr: "10.0.0.2:47800".parse().unwrap(),
            seconds: 60,
            scorecard: false,
            full_colour: true,
            sound_steady: false,
            pauses: 1,
            view: None,
            present: 0,
            send_refresh: false,
        };
        let mut h = queue_handler();
        set_allowed(false);
        assert_eq!(h(&p, "PC"), TEST_NOT_ALLOWED);
        record(&p, "PC", TEST_NOT_ALLOWED);
        assert!(summary().contains("test 1 from PC (viewing 10.0.0.2:47800): refused: not allowed (the setting here reads off)"));
        set_allowed(true);
        assert_eq!(h(&p, "PC"), TEST_STARTED);
        assert_eq!(h(&p, "PC"), TEST_BUSY);
        assert_eq!(take(), Some((p, "PC".to_string())));
        assert_eq!(take(), None);
        set_allowed(false);
    }
}
