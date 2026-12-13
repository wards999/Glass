//! `glass test VIEWER HOST [options]` (ADR 0038): one machine runs test
//! sessions between any two of the user's machines. VIEWER is asked to
//! start a viewer session to HOST (or this PC runs it, for `here`); then
//! both ends' results are read and the lines that matter printed. Each
//! machine that views must allow it (Settings → Test sessions).
//!
//! ```text
//! glass test VIEWER HOST [--scorecard] [--seconds S] [--colour 444|420]
//!            [--give-up-quickly | --wait-out-pauses | --compare-pauses | --ab]
//!            [--sound-steady] [--view mac|fit|space|larger] [--present 0|1|2] [--repeat N]
//! ```
//!
//! VIEWER and HOST: a name as `glass find` lists it (any part of it), an
//! address:port, or `here` for this PC. `--ab`: give up quickly and wait them out by turns,
//! one session each (with `--repeat`, the pairs). Results go to
//! `%LOCALAPPDATA%\Glass\tests\ID.txt` too.

use crate::win::browse;
use glass_core::identity::fingerprint_hex;
use glass_core::net::Client;
use glass_core::testreq::{reply_text, TestPlan};

const NL: &str = "\n";
const NL2: &str = "\n\n";
use std::error::Error;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

type Res<T> = Result<T, Box<dyn Error>>;

/// A machine on the network: its name and where it listens.
#[derive(Clone)]
pub(crate) struct Machine {
    pub name: String,
    pub addr: SocketAddr,
    pub here: bool,
    /// A Mac (m5-test160: the suite's other direction runs for these).
    pub mac: bool,
}

/// Every Glass machine the network shows (this one included), after
/// browsing for a few seconds.
pub(crate) fn machines(own_fp: &str) -> Res<Vec<Machine>> {
    browse::start()?;
    std::thread::sleep(Duration::from_secs(3));
    let list = browse::list();
    browse::stop();
    let mut out = Vec::new();
    for f in list {
        let Ok(ip) = f.address.parse::<std::net::IpAddr>() else {
            continue;
        };
        out.push(Machine {
            here: f
                .fp
                .as_deref()
                .is_some_and(|fp| own_fp.starts_with(&fp.to_ascii_lowercase())),
            mac: f.os.as_deref() == Some("mac"),
            name: f.name,
            addr: SocketAddr::new(ip, f.port),
        });
    }
    Ok(out)
}

pub(crate) fn pick<'a>(all: &'a [Machine], want: &str) -> Res<&'a Machine> {
    // An address alone: the machine at it, whatever its port (m5-test160:
    // `suite 192.168.4.32` asked for that machine by name and failed).
    if let Ok(ip) = want.parse::<std::net::IpAddr>() {
        if let Some(m) = all.iter().find(|m| m.addr.ip() == ip) {
            return Ok(m);
        }
    }
    // An address (a test host on this PC, say) works as a name.
    let want_addr = want
        .parse::<std::net::IpAddr>()
        .map(|ip| SocketAddr::new(ip, glass_core::protocol::DEFAULT_PORT))
        .or_else(|_| want.parse::<SocketAddr>());
    if let Ok(addr) = want_addr {
        return Ok(all.iter().find(|m| m.addr == addr).unwrap_or_else(|| {
            Box::leak(Box::new(Machine {
                name: want.to_string(),
                addr,
                here: false,
                mac: false,
            }))
        }));
    }
    if want.eq_ignore_ascii_case("here") {
        return all
            .iter()
            .find(|m| m.here)
            .ok_or_else(|| "this PC isn't sharing (start sharing in Glass first)".into());
    }
    let w = want.to_lowercase();
    let exact: Vec<_> = all.iter().filter(|m| m.name.to_lowercase() == w).collect();
    let part: Vec<_> = all
        .iter()
        .filter(|m| m.name.to_lowercase().contains(&w))
        .collect();
    match (exact.as_slice(), part.as_slice()) {
        ([m], _) | ([], [m]) => Ok(m),
        ([], []) => Err(format!(
            "{want} isn't sharing on this network (seen: {})",
            all.iter()
                .map(|m| m.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )
        .into()),
        _ => Err(format!("{want} matches more than one machine: be more exact").into()),
    }
}

/// The section of a results text (`===== FILE =====` blocks) that has `needle`.
fn section_with<'a>(text: &'a str, needle: &str) -> Option<&'a str> {
    text.split("===== ").find(|s| s.contains(needle))
}

/// The newest host log in a results text (they come newest first).
fn newest_host(text: &str) -> Option<&str> {
    // The Glass service keeps its host results in `agent-results.txt`.
    text.split("===== ")
        .find(|s| s.starts_with("host-") || s.starts_with("agent-results"))
}

/// The lines worth seeing from a viewer's or host's log.
fn key_lines(log: &str) -> String {
    const KEEP: [&str; 25] = [
        "late scrolling pictures",
        "power (this Mac",
        "display mode:",
        "heat (macOS",
        "frame rate (M5)",
        "video:",
        "delay while copying:",
        "file transfer:",
        "A/V (M4b):",
        "Live:",
        "Session with",
        "test ",
        "sharpness:",
        "smoothness:",
        "delay:",
        "received ",
        "packets ",
        "FEC (M4):",
        "Wi-Fi pauses compared",
        "worst stalls",
        "worst moments",
        "Wi-Fi spikes",
        "sound (M4b):",
        "capture -> screen",
        "capture → screen",
    ];
    log.lines()
        .filter(|l| {
            let l = l.trim_start();
            KEEP.iter().any(|k| l.starts_with(k)) || l.starts_with('(')
        })
        .map(|l| format!("  {}\n", l.trim()))
        .collect()
}

fn local_results() -> String {
    glass_core::results::gather()
}

/// Waits for the viewer's log of test `id` to say it ended; returns it.
fn wait_viewer(
    device: &std::sync::Arc<glass_core::identity::Device>,
    viewer: &Machine,
    id: u32,
    limit: Duration,
) -> Res<String> {
    let needle = format!("test {id}:");
    let start = Instant::now();
    let mut seen = false;
    while start.elapsed() < limit {
        std::thread::sleep(Duration::from_secs(5));
        let text = if viewer.here {
            local_results()
        } else {
            match Client::fetch_results(device, &viewer.addr.ip().to_string(), viewer.addr.port()) {
                Ok(t) => t,
                Err(_) => continue, // busy hosting a moment, or the network: try again
            }
        };
        if let Some(s) = section_with(&text, &needle) {
            seen = true;
            if s.lines()
                .any(|l| l.starts_with("Live:") && l.contains("(ended:"))
            {
                return Ok(s.to_string());
            }
        } else if !seen && start.elapsed() > Duration::from_secs(40) {
            return Err(format!(
                "{} didn't start the session (no results for test {id})",
                viewer.name
            )
            .into());
        }
    }
    Err(format!(
        "test {id} on {} didn't end within {} s",
        viewer.name,
        limit.as_secs()
    )
    .into())
}

pub fn run(args: &[String]) -> Res<()> {
    let usage = "usage: glass test VIEWER HOST [--scorecard] [--seconds S] [--colour 444|420] [--give-up-quickly | --wait-out-pauses | --compare-pauses | --ab] [--sound-steady] [--view mac|fit|space|larger] [--present 0|1|2] [--send1x] [--repeat N]";
    let (Some(v), Some(h)) = (args.first(), args.get(1)) else {
        return Err(usage.into());
    };
    let mut plan = TestPlan {
        id: 0,
        addr: SocketAddr::from(([0, 0, 0, 0], 0)),
        seconds: 0,
        scorecard: false,
        full_colour: false,
        sound_steady: false,
        pauses: 1,
        view: None,
        present: 0,
        send_refresh: false,
    };
    let (mut repeat, mut ab) = (1u32, false);
    let mut it = args[2..].iter();
    while let Some(a) = it.next() {
        let mut val = || it.next().ok_or_else(|| format!("{a} needs a value"));
        match a.as_str() {
            "--scorecard" => plan.scorecard = true,
            "--seconds" => plan.seconds = val()?.parse()?,
            "--colour" | "--color" => plan.full_colour = matches!(val()?.as_str(), "444" | "4:4:4"),
            "--give-up-quickly" => plan.pauses = 0,
            "--wait-out-pauses" => plan.pauses = 1,
            "--compare-pauses" => plan.pauses = 2,
            "--ab" => ab = true,
            "--sound-steady" => plan.sound_steady = true,
            "--present" => plan.present = val()?.parse::<u8>()?.min(3),
            "--send1x" => plan.send_refresh = true,
            "--view" => {
                plan.view = Some(match val()?.as_str() {
                    "mac" | "host" => 0,
                    "fit" => 1,
                    "space" => 2,
                    "larger" => 3,
                    x => return Err(format!("--view {x}: use mac, fit, space or larger").into()),
                })
            }
            "--repeat" => repeat = val()?.parse::<u32>()?.max(1),
            x => return Err(format!("unknown argument {x}\n{usage}").into()),
        }
    }
    if !plan.scorecard && plan.seconds == 0 {
        plan.seconds = 60;
    }
    let device = crate::device()?;
    let own = fingerprint_hex(&device.fingerprint());
    println!("Looking for the machines…");
    let all = machines(&own)?;
    let viewer = pick(&all, v)?.clone();
    let host = pick(&all, h)?.clone();
    if viewer.addr == host.addr {
        return Err("the viewer and the host are the same machine".into());
    }
    plan.addr = host.addr;
    let dir = std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Glass")
        .join("tests");
    std::fs::create_dir_all(&dir)?;
    let limit = Duration::from_secs(if plan.scorecard {
        150
    } else {
        plan.seconds as u64 + 90
    });
    let runs = if ab { repeat * 2 } else { repeat };
    for n in 0..runs {
        let mut p = plan;
        if ab {
            p.pauses = (n % 2) as u8; // give up quickly, then wait them out
        }
        p.id = (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_millis()
            % 1_000_000_000) as u32;
        let what = ["give up quickly", "wait them out", "compare both"][p.pauses as usize];
        println!(
            "\n== test {} ({}/{runs}): {} views {}{}, Wi-Fi pauses: {what}",
            p.id,
            n + 1,
            viewer.name,
            host.name,
            if p.scorecard {
                ", scorecard".to_string()
            } else {
                format!(", {} s", p.seconds)
            },
        );
        let viewer_log = if viewer.here {
            let exe = std::env::current_exe()?;
            let out = std::process::Command::new(exe)
                .args(p.connect_args())
                .output()?;
            let text = local_results();
            section_with(&text, &format!("test {}:", p.id))
                .map(str::to_string)
                .ok_or_else(|| {
                    format!(
                        "the session here didn't start: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    )
                })?
        } else {
            let code = Client::request_test(
                &device,
                &viewer.addr.ip().to_string(),
                viewer.addr.port(),
                &p,
            )
            .map_err(|e| format!("{}: {e:?}", viewer.name))?;
            if code != glass_core::protocol::TEST_STARTED {
                // Its own note on the request, if it keeps one (m5-test115+).
                let note = Client::fetch_results(
                    &device,
                    &viewer.addr.ip().to_string(),
                    viewer.addr.port(),
                )
                .ok()
                .and_then(|t| {
                    let i = t.find("===== test requests")?;
                    let rest = &t[i..];
                    let end = rest.find(NL2).unwrap_or(rest.len());
                    Some(format!("{NL}{}", &rest[..end]))
                })
                .unwrap_or_default();
                return Err(format!("{}: {}{note}", viewer.name, reply_text(code)).into());
            }
            wait_viewer(&device, &viewer, p.id, limit)?
        };
        // The host's side, written as its session ended.
        std::thread::sleep(Duration::from_secs(3));
        let host_text = if host.here {
            local_results()
        } else {
            match Client::fetch_results(&device, &host.addr.ip().to_string(), host.addr.port()) {
                Ok(t) => t,
                Err(e) => format!(
                    "===== host-?
  (couldn't read its results: {e:?})
"
                ),
            }
        };
        let host_log = newest_host(&host_text).unwrap_or(
            "  (no host log)
",
        );
        print!(
            "{}:\n{}{}:\n{}",
            viewer.name,
            key_lines(&viewer_log),
            host.name,
            key_lines(host_log)
        );
        std::fs::write(
            dir.join(format!("{}.txt", p.id)),
            format!("===== {viewer_log}\n===== {host_log}"),
        )?;
        std::thread::sleep(Duration::from_secs(3));
    }
    println!("\n(saved in {})", dir.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_test_section_and_the_lines_that_matter() {
        let text = "===== viewer-2.txt (written 1 min ago) =====\nGlass\nLive: Mac 1.2.3.4:47800 (paired, encrypted)  x, 40.0 s (ended: scorecard done)\n  test 77: started from another machine (ADR 0038)\n  sharpness: 6 of 6 PASS\n  noise\n===== host-1.txt =====\nGlass\nSession with x ended\n  worst moments (M5): a\n";
        let v = section_with(text, "test 77:").unwrap();
        assert!(v.contains("ended: scorecard done"));
        let k = key_lines(v);
        assert!(k.contains("Live: Mac") && k.contains("test 77:") && k.contains("sharpness:"));
        assert!(!k.contains("noise"));
        assert!(key_lines(newest_host(text).unwrap()).contains("worst moments"));
        assert!(section_with(text, "test 78:").is_none());
    }

    #[test]
    fn picks_machines_by_part_of_the_name() {
        let m = |name: &str, here| Machine {
            name: name.into(),
            addr: "10.0.0.1:47800".parse().unwrap(),
            here,
            mac: false,
        };
        let all = vec![
            m("QUIETPC", false),
            m("QUIETPC22", true),
            m("Simon\u{2019}s MacBook Air", false),
        ];
        assert_eq!(pick(&all, "quietpc").unwrap().name, "QUIETPC");
        assert_eq!(
            pick(&all, "macbook").unwrap().name,
            "Simon\u{2019}s MacBook Air"
        );
        assert_eq!(pick(&all, "here").unwrap().name, "QUIETPC22");
        assert!(pick(&all, "QUIET").is_err());
        assert!(pick(&all, "linux").is_err());
    }
}
