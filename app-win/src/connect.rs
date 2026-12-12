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
    // `--set`: values for this session only (the suite's scorecards).
    let mut set: Vec<(u8, u32)> = Vec::new();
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
            "--browser" => opts.photos = Some((Source::Page, Vec::new())),
            "--photos-own" => {
                // A folder on this PC: its pictures are sent to the host.
                let f = val()?.clone();
                let files = glass_core::phototest::own_photos(std::path::Path::new(&f))
                    .map_err(|e| format!("--photos-own {f}: {e}"))?;
                opts.photos = Some((Source::Own(files), Vec::new()))
            }
            "--try" => trials = parse_trials(val()?)?,
            "--set" => {
                set = glass_core::tuning::parse(val()?).map_err(|e| format!("--set: {e}"))?
            }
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
    for &(k, v) in &set {
        client.send_tune(k, v);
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
    let mut combos: Vec<Vec<(u8, u32)>> = vec![Vec::new()];
    for part in spec.split_whitespace() {
        let (k, vs) = part
            .split_once('=')
            .ok_or_else(|| format!("--try: {part}: use key=v1,v2"))?;
        let key = glass_core::tuning::key(k).ok_or_else(|| {
            format!(
                "--try: {k}: use one of {}",
                glass_core::tuning::NAMES
                    .iter()
                    .map(|n| n.0)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })?;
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
    glass_core::tuning::describe(c)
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

/// `glass-cli suite HOST [--try "k=v1,v2 ..."] [--colour 444|420]
/// [--only scorecard,photos,browser]` (m5-test140): every workload for each
/// setting, in one table, so a setting is kept only if nothing got worse.
/// The scorecard (desktop text, scrolling, video, typing, files, sound),
/// one session a setting; then the photo and browser tests, every setting
/// in one session each. Each part runs as `glass-cli connect`.
pub fn suite(args: &[String]) -> Res<()> {
    let mut host: Option<String> = None;
    let (mut spec, mut colour, mut only) = (String::new(), "444".to_string(), String::new());
    // The other way's present modes (m5-test165: the Mac viewer's, a trial).
    let mut presents = vec!["0".to_string()];
    // ... and whether this PC sends at the viewer's refresh (m5-test171).
    let mut send1x = vec!["0".to_string()];
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = || {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{a} needs a value"))
        };
        match a.as_str() {
            "--try" => spec = val()?,
            "--colour" | "--color" => colour = val()?,
            "--only" => only = val()?,
            "--present" => presents = val()?.split(',').map(|p| p.trim().to_string()).collect(),
            "--send1x" => send1x = val()?.split(',').map(|p| p.trim().to_string()).collect(),
            s if host.is_none() && !s.starts_with("--") => host = Some(s.to_string()),
            s => return Err(format!("unknown argument {s}").into()),
        }
    }
    let host = host.ok_or(
        "usage: glass-cli suite HOST [--try \"k=v1,v2 ...\"] [--colour 444|420] [--only scorecard,back,photos,browser] [--present 0,1,2] [--send1x 0,1]",
    )?;
    // One lookup for both ways (m5-test160): this PC connects to its
    // address, `glass test` asks it by name; a name or an address works.
    let (addr, name, is_mac) = {
        let device = crate::device()?;
        let own = glass_core::identity::fingerprint_hex(&device.fingerprint());
        let all = crate::testrun::machines(&own)?;
        match crate::testrun::pick(&all, &host) {
            Ok(m) => (m.addr.to_string(), m.name.clone(), m.mac),
            // Not seen on the network: as given (an address still works).
            Err(_) => (host.clone(), host.clone(), false),
        }
    };
    let explicit = |p: &str| only.split(',').any(|o| o.trim() == p);
    // The other way only where it's a real viewer by default: the Mac
    // (QUIETPC runs headless); `--only back` asks any machine.
    let wants = |p: &str| {
        if p == "back" {
            explicit(p) || (only.is_empty() && is_mac)
        } else {
            only.is_empty() || explicit(p)
        }
    };
    let host = name;
    let trials = if spec.is_empty() {
        vec![Vec::new()]
    } else {
        parse_trials(&spec)?
    };
    let saved = glass_core::tuning::load();
    let names: Vec<String> = trials
        .iter()
        .map(|t| {
            if t.is_empty() {
                "saved".to_string()
            } else {
                trial_name(t)
            }
        })
        .collect();
    println!(
        "{}\nSuite against {host}: {} setting{} ({}), saved tuning: {}. It takes this PC's screen; leave {host} alone meanwhile.",
        crate::banner(),
        trials.len(),
        if trials.len() == 1 { "" } else { "s" },
        names.join(" | "),
        if saved.is_empty() {
            "none (the built-in values)".to_string()
        } else {
            glass_core::tuning::describe(&saved)
        }
    );
    let exe = std::env::current_exe()?;
    let mut raw = String::new();
    let mut run = |what: &str, extra: Vec<String>| -> String {
        println!("  {what} ...");
        let mut a = vec![
            "connect".to_string(),
            addr.clone(),
            "--colour".into(),
            colour.clone(),
        ];
        a.extend(extra);
        let out = std::process::Command::new(&exe)
            .args(&a)
            .output()
            .map(|o| {
                String::from_utf8_lossy(&o.stdout).to_string() + &String::from_utf8_lossy(&o.stderr)
            })
            .unwrap_or_else(|e| format!("couldn't run it: {e}"));
        raw.push_str(&format!("==== {what}: glass-cli {}\n{out}\n", a.join(" ")));
        out
    };
    let mut cards: Vec<String> = Vec::new();
    let mut names = names;
    if wants("scorecard") {
        for (t, name) in trials.iter().zip(names.clone()) {
            let mut extra = vec!["--scorecard".to_string()];
            if !t.is_empty() {
                extra.push("--set".into());
                extra.push(glass_core::tuning::describe(t));
            }
            cards.push(run(&format!("scorecard, {name}"), extra));
        }
    }
    let mut back_raw = String::new();
    // The other way (m5-test159): HOST views this PC, started from here
    // (`glass test`, ADR 0038; HOST must allow test sessions). With its
    // own saved tuning: --try values are this viewer's.
    let backs: Vec<(&String, &String)> = presents
        .iter()
        .flat_map(|p| send1x.iter().map(move |s| (p, s)))
        .filter(|_| wants("back"))
        .collect();
    for (present, one) in backs {
        let mut tag = if presents.len() > 1 {
            format!(", present={present}")
        } else {
            String::new()
        };
        if send1x.len() > 1 {
            tag += &format!(", send1x={one}");
        }
        println!("  scorecard, {host} views this PC{tag} ...");
        let mut a = vec![
            "test".to_string(),
            host.clone(),
            "here".into(),
            "--scorecard".into(),
            "--colour".into(),
            colour.clone(),
            "--present".into(),
            present.clone(),
        ];
        if one == "1" {
            a.push("--send1x".into());
        }
        let out = std::process::Command::new(&exe)
            .args(&a)
            .output()
            .map(|o| {
                String::from_utf8_lossy(&o.stdout).to_string() + &String::from_utf8_lossy(&o.stderr)
            })
            .unwrap_or_else(|e| format!("couldn't run it: {e}"));
        back_raw += &format!(
            "==== {host} views this PC{tag}: glass-cli {}\n{out}\n",
            a.join(" ")
        );
        if out.contains("sharpness:") || out.contains("Live:") {
            names.push(format!("{host} views this PC{tag}"));
            cards.push(out);
        } else {
            println!(
                "    not run: {}",
                out.lines().last().unwrap_or("no answer").trim()
            );
        }
    }
    let try_args = || -> Vec<String> {
        if spec.is_empty() {
            Vec::new()
        } else {
            vec!["--try".into(), spec.clone()]
        }
    };
    let photos = if wants("photos") {
        let mut e = vec!["--photos".to_string()];
        e.extend(try_args());
        run("photo test (JPEGView)", e)
    } else {
        String::new()
    };
    let browser = if wants("browser") {
        let mut e = vec!["--browser".to_string()];
        e.extend(try_args());
        run("browser test (default browser)", e)
    } else {
        String::new()
    };
    let file = default_dir().unwrap_or_default().join(format!(
        "suite-{}.txt",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    ));
    raw.push_str(&back_raw);
    let _ = std::fs::write(&file, &raw);
    let table = suite_table(&names, &cards, &photos, &browser);
    println!("\n{table}\n(each part's full results: {})", file.display());
    Ok(())
}

/// The number after `marker` in `s` (its `n`th place).
fn num_after(s: &str, marker: &str, n: usize) -> Option<f64> {
    let rest = s.split(marker).nth(n + 1)?;
    let t: String = rest
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.' || *c == '-' || *c == '+')
        .collect();
    t.parse().ok()
}

fn line_with<'a>(text: &'a str, start: &str) -> Option<&'a str> {
    text.lines().find(|l| l.trim_start().starts_with(start))
}

/// A trial's line in the photo or browser report (`i`th trial).
fn trial_line(text: &str, i: usize) -> Option<&str> {
    let header = if text.contains("browser (m5-test140)") {
        "browser ("
    } else {
        "photos ("
    };
    text.lines()
        .skip_while(|l| !l.starts_with(header))
        .skip(1)
        .take_while(|l| l.starts_with("  "))
        .nth(i)
}

/// One row: a label, each setting's cell and its number (for the
/// comparison with the first), and whether lower is better and by how much
/// a change counts.
type Row = (&'static str, Vec<(String, Option<f64>)>, bool, f64);

fn suite_table(names: &[String], cards: &[String], photos: &str, browser: &str) -> String {
    let f = |v: Option<f64>| v.map_or("-".to_string(), |x| format!("{x}"));
    let mut rows: Vec<Row> = Vec::new();
    let mut card_row =
        |label, lower: bool, tol: f64, get: &dyn Fn(&str) -> (String, Option<f64>)| {
            if !cards.is_empty() {
                rows.push((label, cards.iter().map(|c| get(c)).collect(), lower, tol));
            }
        };
    card_row("text sharp p50/worst ms", true, 15.0, &|c| {
        let l = line_with(c, "sharpness:").unwrap_or("");
        let (p, w) = (num_after(l, "after p50 ", 0), num_after(l, "worst ", 0));
        (format!("{}/{}", f(p), f(w)), w)
    });
    card_row("scrolling late /1000", true, 2.0, &|c| {
        let v = line_with(c, "smoothness:").and_then(|l| num_after(l, "late (", 0));
        (f(v), v)
    });
    card_row("video off beat /1000", true, 5.0, &|c| {
        let v = line_with(c, "video:").and_then(|l| num_after(l, "off the beat (", 0));
        (f(v), v)
    });
    card_row("video host encode max ms", true, 10.0, &|c| {
        let v = line_with(c, "video:").and_then(|l| num_after(l, ", max ", 0));
        (f(v), v)
    });
    card_row("typing p50/p99 ms", true, 5.0, &|c| {
        let l = line_with(c, "delay: input").unwrap_or("");
        let (p, q) = (num_after(l, "p50 ", 0), num_after(l, "p99 ", 0));
        (format!("{}/{}", f(p), f(q)), q)
    });
    card_row("typing while copying p50/p99", true, 5.0, &|c| {
        let l = line_with(c, "delay while copying:").unwrap_or("");
        let (p, q) = (num_after(l, "p50 ", 0), num_after(l, "p99 ", 0));
        (format!("{}/{}", f(p), f(q)), q)
    });
    card_row("files down/up MB/s", false, 3.0, &|c| {
        let l = line_with(c, "file transfer:").unwrap_or("");
        let (d, u) = (num_after(l, " s (", 0), num_after(l, " s (", 1));
        (
            format!("{}/{}", f(d), f(u)),
            d.zip(u).map(|(a, b)| a.min(b)),
        )
    });
    card_row("sound gaps/patched/skipped ms", true, 2.0, &|c| {
        let l = line_with(c, "sound (M4b):").unwrap_or("");
        let (g, p, s) = (
            num_after(l, "| gaps ", 0),
            num_after(l, "| concealed ", 0),
            num_after(l, "skipped ", 0),
        );
        (
            format!("{}/{}/{}", f(g), f(p), f(s)),
            g.zip(p).map(|(a, b)| a + b + s.unwrap_or(0.0) / 10.0),
        )
    });
    card_row("sound behind picture ms", true, 10.0, &|c| {
        let v = line_with(c, "A/V (M4b):").and_then(|l| num_after(l, "sound ", 0));
        (f(v), v.map(f64::abs))
    });
    for (label, text) in [("photos", photos), ("browser", browser)] {
        if text.is_empty() {
            continue;
        }
        let cell = |i: usize| -> (String, Option<f64>) {
            let Some(l) = trial_line(text, i) else {
                return ("not run".into(), None);
            };
            let sharp = l.split(" sharp").next().unwrap_or("").trim();
            let sharp: String = sharp
                .split_whitespace()
                .rev()
                .take(3)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join(" ");
            let (p, w) = (num_after(l, "after p50 ", 0), num_after(l, ", worst ", 0));
            (format!("{sharp}, {}/{}", f(p), f(w)), w)
        };
        rows.push((
            if label == "photos" {
                "photos sharp, p50/worst ms"
            } else {
                "browser sharp, p50/worst ms"
            },
            (0..names.len()).map(cell).collect(),
            true,
            30.0,
        ));
        if label == "browser" {
            rows.push((
                "browser scroll gap worst ms",
                (0..names.len())
                    .map(|i| {
                        let v = trial_line(text, i)
                            .and_then(|l| l.split("scroll gap").nth(1))
                            .and_then(|l| num_after(l, "worst ", 0));
                        (f(v), v)
                    })
                    .collect(),
                true,
                15.0,
            ));
        }
    }
    let w0 = rows.iter().map(|r| r.0.len()).max().unwrap_or(10) + 2;
    let wc = names
        .iter()
        .map(|n| n.len())
        .chain(rows.iter().flat_map(|r| r.1.iter().map(|c| c.0.len() + 2)))
        .max()
        .unwrap_or(10)
        + 2;
    let mut out = format!("{:w0$}", "");
    for n in names {
        out.push_str(&format!("{n:wc$}"));
    }
    out.push('\n');
    let mut worse = Vec::new();
    for (label, cells, lower, tol) in &rows {
        out.push_str(&format!("{label:w0$}"));
        let base = cells.first().and_then(|c| c.1);
        for (i, (text, v)) in cells.iter().enumerate() {
            let bad = i > 0
                && match (base, v) {
                    (Some(b), Some(x)) => {
                        if *lower {
                            *x > b + tol
                        } else {
                            *x < b - tol
                        }
                    }
                    (Some(_), None) => true,
                    _ => false,
                };
            if bad {
                worse.push(format!("{} on {label}", names[i]));
            }
            let t = if bad {
                format!("{text} !")
            } else {
                text.clone()
            };
            out.push_str(&format!("{t:wc$}"));
        }
        out.push('\n');
    }
    if names.len() > 1 {
        out.push_str(&if worse.is_empty() {
            format!(
                "Nothing worse than {} beyond the noise allowance.",
                names[0]
            )
        } else {
            format!("Worse than {} (!): {}.", names[0], worse.join("; "))
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{parse_address, save_mode, saved_mode};

    /// The suite reads each report's lines as they are printed.
    #[test]
    fn suite_table_reads_the_reports() {
        let card = |late: &str| {
            format!(
                "  sharpness: 6 of 6 changes reached 45 dB, after p50 32 ms, worst 36 ms | first frame p50 47.1 dB PASS
  smoothness: a new picture every 1 refresh (60 fps) while scrolling: 1 of 568 late ({late} per 1000; target <= 1) FAIL
  video: 30 fps pan, every 15th frame late: 267 of ~266 pictures shown, 0 over 25 ms off the beat (0.0 per 1000; target <= 10, proposed) | capture -> screen p50 13.8 ms, p99 15.8 ms | host encode p50 4.9 ms, p99 7.8 ms, max 8.6 ms PASS
  delay: input -> screen p50 14.3 ms, p99 16.1 ms, max 16.1 ms (n=41) PASS
  delay while copying: input -> screen p50 14.5 ms, p99 16.5 ms, max 16.5 ms (n=44) PASS
  file transfer: 100 MB to this side in 9.7 s (10.4 MB/s), to the host in 1.8 s (54.6 MB/s) FAIL
  sound (M4b): 5202 frames played (7 rebuilt) | concealed 0 | gaps 3 | queued 45 ms, skipped 20 ms to catch up
  A/V (M4b): sound 17 ms behind the picture on average
"
            )
        };
        let photos = "photos (ADR 0042): 6 flicks
  videowait=0            6 of 6 sharp, after p50 220 ms, worst 274 ms | there (soft or not) p50 50 ms, worst 60 | never sharp 0
  videowait=250          5 of 6 sharp, after p50 230 ms, worst 330 ms | there p50 50 ms, worst 60 | never sharp 1
";
        let names = vec!["videowait=0".to_string(), "videowait=250".to_string()];
        let t = super::suite_table(&names, &[card("1.8"), card("9.0")], photos, "");
        assert!(t.contains("32/36"), "{t}");
        assert!(t.contains("14.3/16.1"), "{t}");
        assert!(t.contains("10.4/54.6"), "{t}");
        assert!(t.contains("3/0/20"), "{t}");
        assert!(t.contains("8.6"), "{t}");
        assert!(t.contains("6 of 6, 220/274"), "{t}");
        assert!(t.contains("9 !"), "{t}");
        assert!(t.contains("330 !"), "{t}");
        assert!(t.contains("Worse than videowait=0"), "{t}");
    }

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
