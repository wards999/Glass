//! Saved tuning (m5-test140): the `TUNE_*` values this viewer sends at the
//! start of every session, so a better setting found with the suite is
//! kept without a new build. `glass-cli tune` writes the file; a `--try`
//! trial's own values win over it for that trial.
//!
//! The file: `tune.txt` in Glass's folder (`identity::default_dir`), one
//! `name=value` a line. Host-side settings travel with the viewer, so they
//! apply to whichever host it views.

use crate::protocol::*;
use std::path::PathBuf;

/// Every setting's name (as `--try` and `tune` take them) and key.
pub const NAMES: &[(&str, u8)] = &[
    ("qp", TUNE_STILL_QP),
    ("wait", TUNE_REFINE_AFTER_MS),
    ("input", TUNE_REFINE_AFTER_INPUT_MS),
    ("load", TUNE_LOAD_PCT),
    ("pace", TUNE_PACE),
    ("passes", TUNE_REFINE_PASSES),
    ("yield", TUNE_YIELD),
    ("filecut", TUNE_FILE_CUT),
    ("soundlow", TUNE_SOUND_LOW),
    ("soundtap", TUNE_SOUND_TAP),
    ("soundprio", TUNE_SOUND_PRIO),
    ("scale", TUNE_SCALE),
    ("nackwait", TUNE_NACK_WAIT),
    ("minkb", TUNE_REFINE_MIN_KB),
    ("sharpafter", TUNE_FIRST_SHARP_MS),
    ("rateticks", TUNE_RATE_TICKS),
    ("filertt", TUNE_FILE_RTT),
    ("sharpbig", TUNE_SHARP_BIG_KB),
    ("videowait", TUNE_VIDEO_WAIT_MS),
    ("gpuawake", TUNE_GPU_AWAKE),
    ("ratepeak", TUNE_RATE_PEAK),
    ("rateclimb", TUNE_RATE_CLIMB),
    ("sharpsend", TUNE_SHARP_SEND_MS),
    ("awakelevel", TUNE_AWAKE_LEVEL),
    ("awakeidle", TUNE_AWAKE_IDLE_S),
    ("awakebig", TUNE_AWAKE_BIG_KB),
    ("awakearea", TUNE_AWAKE_AREA),
    ("stillarea", TUNE_STILL_AREA),
    ("filefirst", TUNE_FILE_FIRST),
    ("encodetest", TUNE_ENCODE_TEST),
    ("macquality", TUNE_MAC_QUALITY),
    ("macstill", TUNE_MAC_STILL_MS),
    ("send1x", TUNE_SEND_REFRESH),
];

pub fn key(name: &str) -> Option<u8> {
    NAMES.iter().find(|n| n.0 == name).map(|n| n.1)
}

pub fn name(key: u8) -> &'static str {
    NAMES.iter().find(|n| n.1 == key).map_or("?", |n| n.0)
}

/// "name=v name=v".
pub fn describe(values: &[(u8, u32)]) -> String {
    values
        .iter()
        .map(|&(k, v)| format!("{}={v}", name(k)))
        .collect::<Vec<_>>()
        .join(" ")
}

/// `name=value` pairs (spaces or new lines between); an unknown name or a
/// value that isn't a number is an error.
pub fn parse(text: &str) -> Result<Vec<(u8, u32)>, String> {
    let mut out: Vec<(u8, u32)> = Vec::new();
    for part in text.split_whitespace() {
        let (n, v) = part
            .split_once('=')
            .ok_or_else(|| format!("{part}: use name=value"))?;
        let k = key(n).ok_or_else(|| {
            format!(
                "{n}: not a setting (one of {})",
                NAMES.iter().map(|n| n.0).collect::<Vec<_>>().join(", ")
            )
        })?;
        let v: u32 = v.parse().map_err(|_| format!("{part}: not a number"))?;
        out.retain(|x| x.0 != k);
        out.push((k, v));
    }
    Ok(out)
}

pub fn path() -> Option<PathBuf> {
    crate::identity::default_dir().map(|d| d.join("tune.txt"))
}

/// The saved values (none if there's no file or it doesn't parse).
pub fn load() -> Vec<(u8, u32)> {
    path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|t| parse(&t).ok())
        .unwrap_or_default()
}

pub fn save(values: &[(u8, u32)]) -> std::io::Result<()> {
    let p = path().ok_or_else(|| std::io::Error::other("no folder for Glass's settings"))?;
    if values.is_empty() {
        return match std::fs::remove_file(&p) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    let mut text = String::new();
    for &(k, v) in values {
        text.push_str(&format!("{}={v}\n", name(k)));
    }
    std::fs::write(p, text)
}

/// The saved tuning after `args` ("name=value", "name=-" drops one,
/// "--reset" clears all), saved if anything was given: the `tune` command
/// of both apps (Windows' glass-cli, the Mac's GlassMac, m5-test155).
pub fn edit(args: &[&str]) -> Result<Vec<(u8, u32)>, String> {
    let mut values = load();
    if args.contains(&"--reset") {
        values.clear();
    } else {
        let (drop, set): (Vec<&str>, Vec<&str>) = args.iter().partition(|a| a.ends_with("=-"));
        for d in drop {
            let n = d.trim_end_matches("=-");
            let k = key(n).ok_or_else(|| format!("{n}: not a setting"))?;
            values.retain(|v| v.0 != k);
        }
        for (k, v) in parse(&set.join(" "))? {
            values.retain(|x| x.0 != k);
            values.push((k, v));
        }
    }
    if !args.is_empty() {
        save(&values).map_err(|e| e.to_string())?;
    }
    Ok(values)
}

/// At a session's start: the saved values the session hasn't been given
/// already (a trial's own win).
pub fn apply(client: &crate::net::Client) {
    for (k, v) in load() {
        if client.trial(k).is_none() {
            client.send_tune(k, v);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_describes() {
        let v = parse("videowait=250 minkb=100\nvideowait=150").unwrap();
        assert_eq!(
            v,
            vec![(TUNE_REFINE_MIN_KB, 100), (TUNE_VIDEO_WAIT_MS, 150)]
        );
        assert_eq!(describe(&v), "minkb=100 videowait=150");
        assert!(parse("nosuch=1").is_err());
        assert!(parse("minkb=x").is_err());
        assert!(NAMES.iter().all(|n| n.1 < TUNE_KEYS));
    }
}
