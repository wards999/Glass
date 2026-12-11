//! `glass connect`: pair with a host if needed, then view and control it.
//!
//! `glass connect [HOST[:PORT]] [--pin PIN] [--seconds S] [--windowed]
//!                [--keys pc|labelled] [--view mac|fit|space|larger] [--colour 444|420|auto] [--sound-auto]
//!                [--log FILE] [--scorecard] [--give-up-quickly | --compare-pauses]`
//!
//! Wi-Fi pauses are waited out by default (m5-test113; `--wait-out-pauses`
//! is still accepted). `--give-up-quickly` / `--compare-pauses`: Settings'
//! "Give up quickly" / "Compare both" (off and on every 30 s, each counted
//! apart).
//!
//! `--scorecard` (ADR 0033): the host streams its test scene instead of its
//! screen; this viewer scores it against SPEC §0's targets (about 35 s) and
//! prints the scorecard, which goes into the session log too.
//!
//! `--try "qp=14,16 wait=60,100"` (with `--scorecard`, protocol v18): one
//! scorecard session per combination of trial values (at most 6: about
//! 4 minutes), then a summary and the one to keep: the first that passes
//! every line, else the one with the fewest fails. Keys: `qp` (the still
//! picture's quality frame), `wait` (ms after the last change), `input` (ms
//! after the last input), `load` (% of the frame gap before the frame rate
//! steps down). SPEC section 0, "Good enough": tried in one run, not one
//! build each.
//!
//! View modes (M3c): Ctrl+Alt+Shift+R while viewing cycles the host's own
//! screen and three "fit to this PC" sizes; the last one is remembered per
//! host address (`view-modes.txt`) and asked for when connecting.
//!
//! Keys: with a Mac host the PC's Ctrl acts as ⌘ (so Ctrl+C copies)
//! and Win as ⌃; with a PC host they stay as labelled. `--keys pc|labelled` overrides.

use crate::win::viewer::{self, Options};
use glass_core::identity::{default_dir, fingerprint_short};
use glass_core::keymap::PcModifierRule;
use glass_core::net::{pair_begin, Client, ConnectError};
use glass_core::phototest::Source;
use glass_core::protocol::DEFAULT_PORT;
use std::error::Error;
use std::io::{BufRead, Write};

type Res<T> = Result<T, Box<dyn Error>>;

fn ask(prompt: &str) -> String {
    print!("{prompt}");
    let _ = std::io::stdout().flush();
    let mut s = String::new();
    let _ = std::io::stdin().lock().read_line(&mut s);
    s.trim().to_string()
}

/// "host" or "host:port".
fn parse_address(s: &str) -> Res<(String, u16)> {
    let s = s.trim();
    match s.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() && !h.contains(':') => Ok((h.to_string(), p.parse()?)),
        _ => Ok((s.to_string(), DEFAULT_PORT)),
    }
}

pub fn connect(args: &[String]) -> Res<()> {
    let (mut addr, mut pin, mut seconds, mut log) = (None, None, None, None);
    let mut view: Option<u8> = None;
    let mut trials: Vec<Vec<(u8, u32)>> = Vec::new();
    let mut auto_res = false;
    let mut opts = Options {
        windowed: false,
        seconds: None,
        rule: None, // from the host (Mac: Ctrl acts as ⌘; PC: as labelled)
        // 4:2:0 by default: in m3c-test4 4:4:4 cost ~25 ms on the Mac.
        full_colour: false,
        clipboard: true,
        hook_shortcuts: false,
        variable_refresh: false,
        pace: false,
        scorecard: false,
        photos: None,
        sound_on_host: false,
        game_mouse: false,
        sound_steady: false,
        sound_auto: true,
        wifi_pauses: 1,
        test_id: None,
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = || it.next().ok_or_else(|| format!("{a} needs a value"));
        match a.as_str() {
            "--pin" => pin = Some(val()?.clone()),
            "--seconds" => seconds = Some(val()?.parse::<f64>()?),
            "--log" => log = Some(val()?.clone()),
            "--windowed" => opts.windowed = true,
            "--game-mouse" => opts.game_mouse = true,
            "--sound-steady" => (opts.sound_auto, opts.sound_steady) = (false, true),
            "--sound-lowest" => (opts.sound_auto, opts.sound_steady) = (false, false),
            "--sound-auto" => opts.sound_auto = true,
            "--give-up-quickly" => opts.wifi_pauses = 0,
            "--test-id" => opts.test_id = Some(val()?.parse()?),
            "--wait-out-pauses" => opts.wifi_pauses = 1,
            "--compare-pauses" => opts.wifi_pauses = 2,
            "--scorecard" => opts.scorecard = true,
            "--photos" => opts.photos = Some((Source::Detail, Vec::new())),
            "--photos-wallpapers" => opts.photos = Some((Source::Wallpapers, Vec::new())),
            "--photos-own" => {
                // A folder on this PC: its pictures are sent to the host.
                let f = val()?.clone();
                let files = glass_core::phototest::own_photos(std::path::Path::new(&f))
                    .map_err(|e| format!("--photos-own {f}: {e}"))?;
                opts.photos = Some((Source::Own(files), Vec::new()))
            }
            "--try" => trials = parse_trials(val()?)?,
            "--no-clipboard" => opts.clipboard = false,
            "--hook-shortcuts" => opts.hook_shortcuts = true,
            "--vrr" => opts.variable_refresh = true,
            "--auto-res" => auto_res = true,
            "--colour" | "--color" => {
                opts.full_colour = match val()?.as_str() {
                    "444" | "4:4:4" => true,
                    "420" | "4:2:0" => false,
                    v => return Err(format!("--colour {v}: use 444 or 420").into()),
                }
            }
            "--view" => {
                view = Some(match val()?.as_str() {
                    "mac" | "host" => 0,
                    "fit" => 1,
                    "space" => 2,
                    "larger" => 3,
                    v => return Err(format!("--view {v}: use mac, fit, space or larger").into()),
                })
            }
            "--keys" => {
                opts.rule = Some(match val()?.as_str() {
                    "pc" => PcModifierRule::PcStyle,
                    "labelled" | "labeled" => PcModifierRule::MacStyle,
                    k => return Err(format!("--keys {k}: use pc or labelled").into()),
                })
            }
            s if addr.is_none() && !s.starts_with("--") => addr = Some(s.to_string()),
            s => return Err(format!("unknown argument {s}").into()),
        }
    }
    opts.seconds = seconds;

    let device = crate::device()?;
    println!(
        "{}\nThis PC: \"{}\", id {}",
        crate::banner(),
        device.name,
        fingerprint_short(&device.fingerprint())
    );
    let last_file = default_dir().unwrap_or_default().join("last-host.txt");
    let last = std::fs::read_to_string(&last_file).unwrap_or_default();
    let addr = match addr {
        Some(a) => a,
        None => {
            let prompt = if last.trim().is_empty() {
                "Address of the Mac (Glass on the Mac shows it under Share This Mac): ".to_string()
            } else {
                format!("Address of the Mac [{}]: ", last.trim())
            };
            let a = ask(&prompt);
            if a.is_empty() {
                last.trim().to_string()
            } else {
                a
            }
        }
    };
    if addr.is_empty() {
        return Err("no address given".into());
    }
    let (mut host, mut port) = parse_address(&addr)?;
    // A name (not an address) that DNS doesn't know: Glass's own discovery,
    // as `results` and the app's list (m5-test37: "QUIETPC" didn't resolve).
    if host.parse::<std::net::Ipv4Addr>().is_err()
        && std::net::ToSocketAddrs::to_socket_addrs(&(host.as_str(), port))
            .map(|mut a| !a.any(|a| a.is_ipv4()))
            .unwrap_or(true)
    {
        if let Some((a, p, name)) = crate::find_by_name(&host)? {
            println!("Found {name} at {a}:{p}.");
            (host, port) = (a, p);
        }
    }
    let err = |e: ConnectError| -> Box<dyn Error> { format!("{host}:{port}: {e}").into() };
    let modes_file = default_dir().unwrap_or_default().join("view-modes.txt");
    // --view wins; otherwise the view last used with this host.
    let mode = view.unwrap_or_else(|| saved_mode(&modes_file, &addr));
    if opts.scorecard || opts.photos.is_some() {
        // The file part goes through the session's own clipboard link;
        // this PC's clipboard stays out of it.
        opts.clipboard = false;
    }
    let mut prep = viewer::prepare(mode, opts.full_colour)?;
    if opts.scorecard {
        prep.hello.caps |= glass_core::protocol::CAP_SCORECARD;
    }
    if let Some(p) = opts.photos.as_mut() {
        // The photo test (ADR 0042): every trial in one session, on the
        // host's real screen.
        prep.hello.caps |= glass_core::protocol::CAP_TRIALS;
        p.1 = trials.iter().map(|t| (trial_name(t), t.clone())).collect();
        trials.clear();
    }
    if auto_res {
        prep.hello.caps |= glass_core::protocol::CAP_AUTO_RES;
    }
    let hello = prep.hello;

    let mut fixed_pin = pin;
    let client = loop {
        match Client::connect_with(&device, &host, port, hello) {
            Ok(c) => break c,
            Err(ConnectError::NotPaired) if opts.test_id.is_some() => {
                // A test session (ADR 0038) has nobody to type a PIN: it
                // doesn't pair, and says so in this machine's results.
                return Err(format!("this user's Glass isn't paired with {host}").into());
            }
            Err(ConnectError::NotPaired) => {
                println!("This PC isn't paired with {host} yet. Asking it to show a PIN ...");
                let p = pair_begin(&device, &host, port).map_err(err)?;
                let pin = match fixed_pin.take() {
                    Some(p) => p,
                    None => {
                        println!(
                            "\"{}\" is showing a 6-digit PIN. Pair only with your own devices: \
                             a paired host sees what you type while you view it.",
                            p.host_name()
                        );
                        ask("PIN (Enter to cancel): ")
                            .chars()
                            .filter(char::is_ascii_digit)
                            .collect()
                    }
                };
                if pin.is_empty() {
                    return Err("pairing cancelled".into());
                }
                let name = p.host_name().to_string();
                match p.finish(&pin) {
                    Ok(_) => println!("Paired with \"{name}\"."),
                    Err(ConnectError::WrongPin) if args.iter().all(|a| a != "--pin") => {
                        println!("That PIN wasn't right (or it expired). Try again.");
                    }
                    Err(e) => return Err(err(e)),
                }
            }
            Err(e) => return Err(err(e)),
        }
    };
    let _ = std::fs::write(&last_file, &addr);
    let info = client.info();
    println!(
        "Connected to \"{}\" ({}x{} @ {} Hz, encrypted). Ctrl+Alt+Shift+F: window / full screen, \
         Ctrl+Alt+Shift+R: view ({}), Ctrl+Alt+Shift+Q: disconnect.{}",
        client.peer().name,
        info.width,
        info.height,
        info.fps,
        viewer::mode_name(mode),
        if hello.caps & glass_core::protocol::CAP_HEVC_444 == 0 {
            ""
        } else if opts.full_colour {
            " Full colour (4:4:4) is on when the host can send it (Ctrl+Alt+Shift+C: 4:2:0)."
        } else {
            " Ctrl+Alt+Shift+C: full colour (4:4:4), sharper coloured detail but slower."
        }
    );
    if !trials.is_empty() {
        return run_trials(&device, &host, port, mode, &opts, client, prep, &trials);
    }
    // Like the Glass window: when the connection drops without the host
    // ending it, reconnect for up to 15 s and carry on in the same view.
    let (mut next, mut report, mut last_mode) = (Some((client, prep)), String::new(), mode);
    while let Some((c, prep)) = next.take() {
        let (r, m) = viewer::run(c, prep, opts.clone(), &crate::banner())?;
        report.push_str(&r);
        last_mode = m;
        if !r.contains("(ended: the connection to the host dropped") {
            break;
        }
        println!("The connection dropped: reconnecting for up to 15 s ...");
        let until = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while next.is_none() && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_secs(1));
            let Ok(prep) = viewer::prepare(m, opts.full_colour) else {
                continue;
            };
            if let Ok(c) = Client::connect_with(&device, &host, port, prep.hello) {
                report.push_str("(reconnected after the connection dropped)\n\n");
                next = Some((c, prep));
            }
        }
        if next.is_none() {
            report.push_str("(couldn't reconnect within 15 s)\n");
        }
    }
    save_mode(&modes_file, &addr, last_mode);
    println!("\n{report}");
    if opts.scorecard {
        // Against the earlier runs on this host and colour.
        println!("{}", crate::scorehist::record(&report));
    }
    if let Some(path) = log {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        writeln!(f, "{report}")?;
        println!("(appended to {path})");
    }
    Ok(())
}

/// The view mode last used with `addr`; new hosts start in "fit" (fills
/// this screen, no black bars).
fn saved_mode(file: &std::path::Path, addr: &str) -> u8 {
    std::fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.rsplit_once(' '))
        .find(|(a, _)| *a == addr)
        .and_then(|(_, m)| m.parse().ok())
        .unwrap_or(glass_core::protocol::MODE_FIT)
}

fn save_mode(file: &std::path::Path, addr: &str, mode: u8) {
    let old = std::fs::read_to_string(file).unwrap_or_default();
    let mut lines: Vec<String> = old
        .lines()
        .filter(|l| l.rsplit_once(' ').is_some_and(|(a, _)| a != addr))
        .map(str::to_string)
        .collect();
    lines.push(format!("{addr} {mode}"));
    let _ = std::fs::write(file, lines.join("\n") + "\n");
}

/// `glass-cli debug-keys ADDR[:PORT]`: connects without a window and sends a
/// few harmless F15 presses and pointer moves, to check a host's input path
/// (the device must already be paired). For local checks only.
pub fn debug_keys(args: &[String]) -> Res<()> {
    let target = args
        .first()
        .ok_or("usage: glass-cli debug-keys ADDR[:PORT]")?;
    let (host, port) = match target.rsplit_once(':') {
        Some((h, p)) if p.parse::<u16>().is_ok() => (h.to_string(), p.parse()?),
        _ => (target.clone(), DEFAULT_PORT),
    };
    let device = crate::device()?;
    let prep = viewer::prepare(glass_core::protocol::MODE_FIT, false)?;
    let c = Client::connect_with(&device, &host, port, prep.hello)?;
    std::thread::sleep(std::time::Duration::from_secs(1));
    for i in 0..5u16 {
        c.input_move(30000 + i * 100, 30000);
        c.input_key(0x6A, true); // F15
        std::thread::sleep(std::time::Duration::from_millis(60));
        c.input_key(0x6A, false);
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    std::thread::sleep(std::time::Duration::from_secs(2));
    println!("sent 5 F15 presses");
    drop(c);
    Ok(())
}

/// `--try "qp=14,16 wait=60,100"`: every combination of the values, as
/// (`TUNE_*` key, value) lists; at most 6.
fn parse_trials(spec: &str) -> Res<Vec<Vec<(u8, u32)>>> {
    use glass_core::protocol::{
        TUNE_FILE_CUT, TUNE_FILE_RTT, TUNE_FIRST_SHARP_MS, TUNE_LOAD_PCT, TUNE_NACK_WAIT,
        TUNE_PACE, TUNE_RATE_TICKS, TUNE_REFINE_AFTER_INPUT_MS, TUNE_REFINE_AFTER_MS,
        TUNE_REFINE_MIN_KB, TUNE_REFINE_PASSES, TUNE_SCALE, TUNE_SHARP_BIG_KB, TUNE_SOUND_LOW,
        TUNE_SOUND_PRIO, TUNE_SOUND_TAP, TUNE_STILL_QP, TUNE_VIDEO_WAIT_MS, TUNE_YIELD,
    };
    let mut combos: Vec<Vec<(u8, u32)>> = vec![Vec::new()];
    for part in spec.split_whitespace() {
        let (k, vs) = part
            .split_once('=')
            .ok_or_else(|| format!("--try: {part}: use key=v1,v2"))?;
        let key = match k {
            "qp" => TUNE_STILL_QP,
            "wait" => TUNE_REFINE_AFTER_MS,
            "input" => TUNE_REFINE_AFTER_INPUT_MS,
            "load" => TUNE_LOAD_PCT,
            "pace" => TUNE_PACE,
            "passes" => TUNE_REFINE_PASSES,
            "yield" => TUNE_YIELD,
            "filecut" => TUNE_FILE_CUT,
            "soundlow" => TUNE_SOUND_LOW,
            "soundtap" => TUNE_SOUND_TAP,
            "soundprio" => TUNE_SOUND_PRIO,
            "scale" => TUNE_SCALE,
            "nackwait" => TUNE_NACK_WAIT,
            "minkb" => TUNE_REFINE_MIN_KB,
            "sharpafter" => TUNE_FIRST_SHARP_MS,
            "rateticks" => TUNE_RATE_TICKS,
            "filertt" => TUNE_FILE_RTT,
            "sharpbig" => TUNE_SHARP_BIG_KB,
            "videowait" => TUNE_VIDEO_WAIT_MS,
            _ => {
                return Err(format!(
                "--try: {k}: use qp, wait, input, load, pace, passes, yield, filecut, soundlow, soundtap, soundprio, scale, nackwait, minkb, sharpafter, rateticks, filertt, sharpbig or videowait"
            )
                .into())
            }
        };
        let values: Vec<u32> = vs
            .split(',')
            .map(|v| v.trim().parse::<u32>())
            .collect::<Result<_, _>>()?;
        combos = combos
            .iter()
            .flat_map(|c| {
                values.iter().map(move |&v| {
                    let mut c = c.clone();
                    c.push((key, v));
                    c
                })
            })
            .collect();
    }
    if combos.len() > 6 {
        return Err(format!(
            "--try: {} combinations; at most 6 (about 4 minutes), so the run ends in a decision",
            combos.len()
        )
        .into());
    }
    Ok(combos.into_iter().filter(|c| !c.is_empty()).collect())
}

fn trial_name(c: &[(u8, u32)]) -> String {
    use glass_core::protocol::{
        TUNE_FILE_CUT, TUNE_FILE_RTT, TUNE_FIRST_SHARP_MS, TUNE_LOAD_PCT, TUNE_NACK_WAIT,
        TUNE_PACE, TUNE_RATE_TICKS, TUNE_REFINE_AFTER_INPUT_MS, TUNE_REFINE_AFTER_MS,
        TUNE_REFINE_MIN_KB, TUNE_REFINE_PASSES, TUNE_SCALE, TUNE_SHARP_BIG_KB, TUNE_SOUND_LOW,
        TUNE_SOUND_PRIO, TUNE_SOUND_TAP, TUNE_STILL_QP, TUNE_VIDEO_WAIT_MS, TUNE_YIELD,
    };
    c.iter()
        .map(|&(k, v)| {
            let n = match k {
                TUNE_STILL_QP => "qp",
                TUNE_REFINE_AFTER_MS => "wait",
                TUNE_REFINE_AFTER_INPUT_MS => "input",
                TUNE_LOAD_PCT => "load",
                TUNE_PACE => "pace",
                TUNE_REFINE_PASSES => "passes",
                TUNE_YIELD => "yield",
                TUNE_FILE_CUT => "filecut",
                TUNE_SOUND_LOW => "soundlow",
                TUNE_SOUND_TAP => "soundtap",
                TUNE_SOUND_PRIO => "soundprio",
                TUNE_SCALE => "scale",
                TUNE_NACK_WAIT => "nackwait",
                TUNE_REFINE_MIN_KB => "minkb",
                TUNE_FIRST_SHARP_MS => "sharpafter",
                TUNE_RATE_TICKS => "rateticks",
                TUNE_FILE_RTT => "filertt",
                TUNE_SHARP_BIG_KB => "sharpbig",
                TUNE_VIDEO_WAIT_MS => "videowait",
                _ => "?",
            };
            format!("{n}={v}")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// One scorecard session per trial (a new connection each: the scene starts
/// again), then the summary and the one to keep.
#[allow(clippy::too_many_arguments)]
fn run_trials(
    device: &std::sync::Arc<glass_core::identity::Device>,
    host: &str,
    port: u16,
    mode: u8,
    opts: &Options,
    first: Client,
    first_prep: viewer::Prepared,
    trials: &[Vec<(u8, u32)>],
) -> Res<()> {
    let mut results: Vec<(String, String)> = Vec::new();
    let mut next = Some((first, first_prep));
    for (i, trial) in trials.iter().enumerate() {
        let (c, prep) = match next.take() {
            Some(x) => x,
            None => {
                std::thread::sleep(std::time::Duration::from_secs(2));
                let mut prep = viewer::prepare(mode, opts.full_colour)?;
                prep.hello.caps |= glass_core::protocol::CAP_SCORECARD;
                let c = Client::connect_with(device, host, port, prep.hello)
                    .map_err(|e| format!("{host}:{port}: {e}"))?;
                (c, prep)
            }
        };
        let name = trial_name(trial);
        println!("Trial {} of {}: {name}", i + 1, trials.len());
        for &(k, v) in trial {
            c.send_tune(k, v);
        }
        // The timing lock is the viewer's half too: on only in its trial.
        let mut o = opts.clone();
        o.pace = trial.contains(&(glass_core::protocol::TUNE_PACE, 1));
        let (r, _) = viewer::run(c, prep, o, &crate::banner())?;
        let card: String = r
            .lines()
            .skip_while(|l| !l.starts_with("scorecard"))
            .take(4)
            .map(|l| format!("{l}\n"))
            .collect();
        results.push((name, card));
    }
    let fails = |card: &str| card.lines().filter(|l| l.ends_with("FAIL")).count();
    let not_run = |card: &str| card.is_empty() || card.contains("not run");
    let best = results
        .iter()
        .filter(|(_, c)| !not_run(c))
        .min_by_key(|(_, c)| fails(c));
    println!("\nTrials ({} sessions):", results.len());
    for (name, card) in &results {
        println!("\n[{name}]\n{card}");
    }
    match best {
        Some((name, card)) if fails(card) == 0 => {
            println!("Keep: {name} (passes every line).")
        }
        Some((name, card)) => println!(
            "Closest: {name} ({} line{} still failing).",
            fails(card),
            if fails(card) == 1 { "" } else { "s" }
        ),
        None => println!("No trial ran (see each one above)."),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{parse_address, save_mode, saved_mode};

    #[test]
    fn modes_are_remembered_per_address() {
        let f = std::env::temp_dir().join(format!("glass-modes-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&f);
        assert_eq!(saved_mode(&f, "192.168.4.28"), 1); // new host: fit
        save_mode(&f, "192.168.4.28", 2);
        save_mode(&f, "mac.local:47811", 1);
        save_mode(&f, "192.168.4.28", 3);
        assert_eq!(saved_mode(&f, "192.168.4.28"), 3);
        assert_eq!(saved_mode(&f, "mac.local:47811"), 1);
        let _ = std::fs::remove_file(&f);
    }

    #[test]
    fn addresses() {
        assert_eq!(
            parse_address("192.168.4.20").unwrap(),
            ("192.168.4.20".into(), 47800)
        );
        assert_eq!(
            parse_address(" mac.local:47811 ").unwrap(),
            ("mac.local".into(), 47811)
        );
        assert!(parse_address("host:notaport").is_err());
    }
}
