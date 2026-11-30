//! Each scorecard compared with the earlier ones against the same host and
//! colour (2026-11-30): a change that makes a line worse than every recent
//! run shows in the report itself, not only when someone compares tables.
//! Kept per viewer in `scorecard-history.txt`; keyed by the host's name and
//! colour, so it works for any machine.

use std::fmt::Write as _;

/// What a scorecard measured (from its report lines).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Card {
    /// Changes that sharpened (of 6), and the worst time to sharp (ms; a
    /// change that never did counts as 10 s).
    pub sharp: u32,
    pub sharp_worst: f64,
    /// Late frames per 1000 while scrolling.
    pub late: f64,
    /// Input → screen (ms).
    pub p50: f64,
    pub p99: f64,
    /// File transfer, to this side and to the host (MB/s).
    pub down: f64,
    pub up: f64,
}

fn num_after(line: &str, key: &str) -> Option<f64> {
    let at = line.find(key)? + key.len();
    let s: String = line[at..]
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    s.parse().ok()
}

/// "HEVC 4:2:0 from QUIETPC" and the card, from a viewer report.
pub fn parse(report: &str) -> Option<(String, Card)> {
    let head = report.lines().find(|l| l.starts_with("scorecard"))?;
    let key = head
        .split(": ")
        .nth(1)?
        .split(" | ")
        .next()?
        .trim()
        .to_string();
    let line = |start: &str| report.lines().find(|l| l.trim_start().starts_with(start));
    let s = line("sharpness:")?;
    let sharp = num_after(s, "sharpness:")? as u32;
    let sharp_worst = if sharp >= 6 {
        num_after(s, "worst")?
    } else {
        10_000.0
    };
    let late = num_after(line("smoothness:")?, "late (")?;
    let d = line("delay:")?;
    let f = line("file transfer:")?;
    let rates: Vec<f64> = f
        .match_indices(" (")
        .filter_map(|(i, _)| num_after(&f[i..], "("))
        .collect();
    Some((
        key,
        Card {
            sharp,
            sharp_worst,
            late,
            p50: num_after(d, "p50")?,
            p99: num_after(d, "p99")?,
            down: *rates.first()?,
            up: *rates.get(1)?,
        },
    ))
}

fn path() -> std::path::PathBuf {
    glass_core::identity::default_dir()
        .unwrap_or_default()
        .join("scorecard-history.txt")
}

fn load() -> Vec<(String, String, Card)> {
    std::fs::read_to_string(path())
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            let n = |i: usize| f.get(i)?.parse::<f64>().ok();
            // A run that was worse than its references isn't one itself: a
            // congested run would widen the range and hide a regression.
            if f.get(9) == Some(&"worse") {
                return None;
            }
            Some((
                f.first()?.to_string(),
                f.get(1)?.to_string(),
                Card {
                    sharp: n(2)? as u32,
                    sharp_worst: n(3)?,
                    late: n(4)?,
                    p50: n(5)?,
                    p99: n(6)?,
                    down: n(7)?,
                    up: n(8)?,
                },
            ))
        })
        .collect()
}

/// How `c` compares with `earlier` (newest last), one line per measure;
/// "WORSE" where it's worse than every one of them by more than the
/// spread runs show anyway.
pub fn compare(c: &Card, earlier: &[Card]) -> String {
    let mut out = String::new();
    // (name, now, earlier values, lower is better, slack)
    let rows: [(&str, f64, Vec<f64>, bool, f64); 6] = [
        (
            "sharpness worst (ms)",
            c.sharp_worst,
            earlier.iter().map(|e| e.sharp_worst).collect(),
            true,
            30.0,
        ),
        (
            "late per 1000",
            c.late,
            earlier.iter().map(|e| e.late).collect(),
            true,
            3.0,
        ),
        (
            "delay p50 (ms)",
            c.p50,
            earlier.iter().map(|e| e.p50).collect(),
            true,
            4.0,
        ),
        (
            "delay p99 (ms)",
            c.p99,
            earlier.iter().map(|e| e.p99).collect(),
            true,
            15.0,
        ),
        (
            "file down (MB/s)",
            c.down,
            earlier.iter().map(|e| e.down).collect(),
            false,
            5.0,
        ),
        (
            "file up (MB/s)",
            c.up,
            earlier.iter().map(|e| e.up).collect(),
            false,
            5.0,
        ),
    ];
    for (name, now, prev, lower, slack) in rows {
        let lo = prev.iter().cloned().fold(f64::INFINITY, f64::min);
        let hi = prev.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
        let worse = if lower {
            now > hi + slack
        } else {
            now < lo - slack
        };
        let _ = writeln!(
            out,
            "    {name:<22} {now:>7.1}   earlier {lo:.1} to {hi:.1}{}",
            if worse { "   WORSE" } else { "" }
        );
    }
    out
}

/// Records this run and returns the comparison with the last three runs
/// against the same host and colour (empty if there are none yet).
pub fn record(report: &str) -> String {
    let Some((key, card)) = parse(report) else {
        return String::new();
    };
    let all = load();
    let earlier: Vec<Card> = all
        .iter()
        .filter(|(k, _, _)| *k == key)
        .map(|(_, _, c)| *c)
        .collect();
    let last3 = &earlier[earlier.len().saturating_sub(3)..];
    // The build that made the report (its first line), else this one.
    let build = report
        .lines()
        .find_map(|l| l.split(" | build ").nth(1))
        .and_then(|b| b.split_whitespace().next())
        .unwrap_or(glass_core::BUILD);
    let text = compare(&card, last3);
    let worse = !last3.is_empty() && text.contains("WORSE");
    let line = format!(
        "{key}\t{build}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
        card.sharp,
        card.sharp_worst,
        card.late,
        card.p50,
        card.p99,
        card.down,
        card.up,
        if worse { "worse" } else { "ok" }
    );
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path())
    {
        use std::io::Write;
        let _ = f.write_all(line.as_bytes());
    }
    if last3.is_empty() {
        return format!("  against earlier runs ({key}): none yet; this one is recorded\n");
    }
    let mut out = format!(
        "  against the last {} run{} here ({key}){}:\n",
        last3.len(),
        if last3.len() == 1 { "" } else { "s" },
        if worse {
            "; not kept as a reference"
        } else {
            ""
        }
    );
    out.push_str(&text);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPORT: &str = "scorecard (ADR 0033): HEVC 4:2:0 from QUIETPC | test scene 2560x1440 @ 165 Hz | targets: SPEC section 0
  sharpness: 6 of 6 changes reached 45 dB, after p50 112 ms, worst 178 ms | first frame p50 46.6 dB FAIL
  smoothness: a new picture every 3 refreshes (55 fps) while scrolling: 4 of 525 late (7.6 per 1000; target <= 1) | interval sd 3.69 ms FAIL
  delay: input -> screen p50 37.2 ms, p99 51.4 ms, max 51.4 ms (n=77; target p50 <= 30, p99 <= 60) LIMIT
  file transfer: 100 MB to this side in 3.1 s (32.7 MB/s), to the host in 2.4 s (41.5 MB/s) (target: 30 MB/s each way, proposed) PASS
";

    #[test]
    fn reads_a_report() {
        let (key, c) = parse(REPORT).unwrap();
        assert_eq!(key, "HEVC 4:2:0 from QUIETPC");
        assert_eq!(
            c,
            Card {
                sharp: 6,
                sharp_worst: 178.0,
                late: 7.6,
                p50: 37.2,
                p99: 51.4,
                down: 32.7,
                up: 41.5
            }
        );
        let never = REPORT.replace(
            "6 of 6 changes reached 45 dB, after p50 112 ms, worst 178 ms",
            "0 of 6 changes reached 45 dB",
        );
        assert_eq!(parse(&never).unwrap().1.sharp_worst, 10_000.0);
    }

    #[test]
    fn flags_only_what_is_worse_than_every_earlier_run() {
        let (_, c) = parse(REPORT).unwrap();
        let base = Card { late: 3.8, ..c };
        let worse = Card { late: 11.4, ..c };
        let text = compare(&worse, &[base, Card { late: 5.7, ..c }]);
        assert!(text
            .lines()
            .any(|l| l.contains("late") && l.ends_with("WORSE")));
        assert_eq!(text.matches("WORSE").count(), 1);
        assert_eq!(
            compare(&c, &[base, Card { late: 9.5, ..c }])
                .matches("WORSE")
                .count(),
            0
        );
    }
}
