//! Updates on request (ADR 0044): "Check for updates" asks GitHub for the
//! newest release, "Update now" downloads this platform's file, checks it
//! against the SHA-256 GitHub publishes for it, and installs it. Nothing
//! is ever fetched or installed on its own.
//!
//! The apps do the fetching (Windows' curl.exe, the Mac's URLSession); this
//! picks the release and checks the file, the same on both.

/// GitHub's list of Glass releases, newest first.
pub const RELEASES_URL: &str = "https://api.github.com/repos/wards999/Glass/releases?per_page=20";

/// A newer build, and this platform's file of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pick {
    pub tag: String,
    pub url: String,
    /// Lowercase hex.
    pub sha256: String,
}

/// "m5-test155" -> (5, 155); other tags (an "r" release, a typo) -> None.
pub fn version(tag: &str) -> Option<(u32, u32)> {
    let rest = tag.strip_prefix('m')?;
    let (m, n) = rest.split_once("-test")?;
    Some((m.parse().ok()?, n.parse().ok()?))
}

/// The newest release in `json` (GitHub's releases list) newer than
/// `current`, with this platform's file: `Glass-win-TAG.zip` (`mac`
/// false) or `Glass-mac-TAG.dmg`, and its published SHA-256. Ok(None):
/// nothing newer. Drafts and files without a fingerprint are skipped.
pub fn pick(json: &str, current: &str, mac: bool) -> Result<Option<Pick>, String> {
    let v = Json::parse(json).ok_or("GitHub's answer wasn't readable")?;
    let Json::Arr(releases) = v else {
        // An error answer ({"message": "API rate limit exceeded ..."}).
        return Err(v
            .get("message")
            .and_then(Json::str)
            .map_or("GitHub's answer wasn't a list of releases".into(), |m| {
                format!("GitHub said: {m}")
            }));
    };
    let have = version(current);
    let mut best: Option<((u32, u32), Pick)> = None;
    for r in &releases {
        if r.get("draft").and_then(Json::bool) == Some(true) {
            continue;
        }
        let Some(tag) = r.get("tag_name").and_then(Json::str) else {
            continue;
        };
        let Some(ver) = version(tag) else { continue };
        if have.is_some_and(|h| ver <= h) || best.as_ref().is_some_and(|b| ver <= b.0) {
            continue;
        }
        let want = if mac {
            format!("Glass-mac-{tag}.dmg")
        } else {
            format!("Glass-win-{tag}.zip")
        };
        let Some(Json::Arr(assets)) = r.get("assets") else {
            continue;
        };
        let found = assets.iter().find_map(|a| {
            (a.get("name").and_then(Json::str) == Some(want.as_str())).then_some(())?;
            let url = a.get("browser_download_url").and_then(Json::str)?;
            let digest = a.get("digest").and_then(Json::str)?;
            let hex = digest.strip_prefix("sha256:")?.to_ascii_lowercase();
            (hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())).then(|| Pick {
                tag: tag.to_string(),
                url: url.to_string(),
                sha256: hex,
            })
        });
        if let Some(p) = found {
            best = Some((ver, p));
        }
    }
    Ok(best.map(|b| b.1))
}

/// The SHA-256 of a file, lowercase hex.
pub fn sha256_file(path: &std::path::Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        ctx.update(&buf[..n]);
    }
    Ok(ctx
        .finish()
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// Just enough JSON for GitHub's answer (objects, arrays, strings with
/// escapes, numbers, true/false/null).
#[derive(Debug, Clone, PartialEq)]
enum Json {
    Null,
    Bool(bool),
    Num,
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    fn parse(text: &str) -> Option<Json> {
        let mut p = Parser {
            s: text.as_bytes(),
            i: 0,
        };
        let v = p.value(0)?;
        p.ws();
        (p.i == p.s.len()).then_some(v)
    }

    fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(kv) => kv.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    fn str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s),
            _ => None,
        }
    }

    fn bool(&self) -> Option<bool> {
        match self {
            Json::Bool(b) => Some(*b),
            _ => None,
        }
    }
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
}

impl Parser<'_> {
    fn ws(&mut self) {
        while self.i < self.s.len() && matches!(self.s[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }

    fn eat(&mut self, b: u8) -> bool {
        self.ws();
        if self.s.get(self.i) == Some(&b) {
            self.i += 1;
            true
        } else {
            false
        }
    }

    fn value(&mut self, depth: u32) -> Option<Json> {
        if depth > 64 {
            return None;
        }
        self.ws();
        match *self.s.get(self.i)? {
            b'{' => {
                self.i += 1;
                let mut kv = Vec::new();
                if self.eat(b'}') {
                    return Some(Json::Obj(kv));
                }
                loop {
                    self.ws();
                    let Json::Str(k) = self.string()? else {
                        return None;
                    };
                    if !self.eat(b':') {
                        return None;
                    }
                    kv.push((k, self.value(depth + 1)?));
                    if self.eat(b',') {
                        continue;
                    }
                    return self.eat(b'}').then_some(Json::Obj(kv));
                }
            }
            b'[' => {
                self.i += 1;
                let mut a = Vec::new();
                if self.eat(b']') {
                    return Some(Json::Arr(a));
                }
                loop {
                    a.push(self.value(depth + 1)?);
                    if self.eat(b',') {
                        continue;
                    }
                    return self.eat(b']').then_some(Json::Arr(a));
                }
            }
            b'"' => self.string(),
            b't' => self.word(b"true", Json::Bool(true)),
            b'f' => self.word(b"false", Json::Bool(false)),
            b'n' => self.word(b"null", Json::Null),
            b'-' | b'0'..=b'9' => {
                while self.i < self.s.len()
                    && matches!(
                        self.s[self.i],
                        b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9'
                    )
                {
                    self.i += 1;
                }
                Some(Json::Num)
            }
            _ => None,
        }
    }

    fn word(&mut self, w: &[u8], v: Json) -> Option<Json> {
        self.s[self.i..].starts_with(w).then(|| {
            self.i += w.len();
            v
        })
    }

    fn string(&mut self) -> Option<Json> {
        if self.s.get(self.i) != Some(&b'"') {
            return None;
        }
        self.i += 1;
        let mut out: Vec<u8> = Vec::new();
        loop {
            let b = *self.s.get(self.i)?;
            self.i += 1;
            match b {
                b'"' => return String::from_utf8(out).ok().map(Json::Str),
                b'\\' => {
                    let e = *self.s.get(self.i)?;
                    self.i += 1;
                    match e {
                        b'"' | b'\\' | b'/' => out.push(e),
                        b'b' => out.push(8),
                        b'f' => out.push(12),
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'u' => {
                            let hex = std::str::from_utf8(self.s.get(self.i..self.i + 4)?).ok()?;
                            self.i += 4;
                            let mut c = u32::from_str_radix(hex, 16).ok()?;
                            // A surrogate pair.
                            if (0xD800..0xDC00).contains(&c) && self.s[self.i..].starts_with(b"\\u")
                            {
                                let lo = std::str::from_utf8(self.s.get(self.i + 2..self.i + 6)?)
                                    .ok()?;
                                let lo = u32::from_str_radix(lo, 16).ok()?;
                                self.i += 6;
                                c = 0x10000
                                    + ((c - 0xD800) << 10)
                                    + (lo.wrapping_sub(0xDC00) & 0x3FF);
                            }
                            let ch = char::from_u32(c).unwrap_or('\u{FFFD}');
                            let mut b4 = [0u8; 4];
                            out.extend_from_slice(ch.encode_utf8(&mut b4).as_bytes());
                        }
                        _ => return None,
                    }
                }
                _ => out.push(b),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rel(tag: &str, draft: bool, files: &[(&str, &str)]) -> String {
        let assets: Vec<String> = files
            .iter()
            .map(|(n, d)| {
                format!(
                    r#"{{"name":"{n}","browser_download_url":"https://example.test/{n}","digest":"{d}","size":12}}"#
                )
            })
            .collect();
        format!(
            r#"{{"tag_name":"{tag}","draft":{draft},"prerelease":true,"body":"line\nwith \"quotes\" é","assets":[{}]}}"#,
            assets.join(",")
        )
    }

    const D: &str = "sha256:D474E8E87D8F257595059A9642D3E485BB733AB8BF0C19D18C03313471574FFC";

    #[test]
    fn picks_the_newest_newer_build_for_this_platform() {
        let json = format!(
            "[{}, {}, {}, {}]",
            rel("m5-test157", true, &[("Glass-win-m5-test157.zip", D)]),
            rel(
                "m5-test156",
                false,
                &[
                    ("Glass-win-m5-test156.zip", D),
                    ("Glass-mac-m5-test156.dmg", D)
                ]
            ),
            rel("m5-test155", false, &[("Glass-win-m5-test155.zip", D)]),
            rel("r1-test1", false, &[("Glass-win-r1-test1.zip", D)]),
        );
        let p = pick(&json, "m5-test155", false).unwrap().unwrap();
        assert_eq!(p.tag, "m5-test156");
        assert_eq!(p.url, "https://example.test/Glass-win-m5-test156.zip");
        assert_eq!(p.sha256, D[7..].to_ascii_lowercase());
        assert_eq!(
            pick(&json, "m5-test155", true).unwrap().unwrap().tag,
            "m5-test156"
        );
        // The draft (157) is skipped; nothing newer than 156.
        assert_eq!(pick(&json, "m5-test156", false).unwrap(), None);
        // A local build newer than any release.
        assert_eq!(pick(&json, "m5-test160", false).unwrap(), None);
    }

    #[test]
    fn needs_this_platforms_file_and_its_fingerprint() {
        let json = format!(
            "[{}, {}]",
            rel("m5-test157", false, &[("Glass-mac-m5-test157.dmg", D)]),
            rel("m5-test156", false, &[("Glass-win-m5-test156.zip", "")]),
        );
        assert_eq!(pick(&json, "m5-test155", false).unwrap(), None);
        assert_eq!(
            pick(&json, "m5-test155", true).unwrap().unwrap().tag,
            "m5-test157"
        );
    }

    #[test]
    fn an_error_answer_says_why() {
        let e = pick(
            r#"{"message":"API rate limit exceeded"}"#,
            "m5-test1",
            false,
        )
        .unwrap_err();
        assert!(e.contains("rate limit"), "{e}");
        assert!(pick("not json", "m5-test1", false).is_err());
    }

    #[test]
    fn versions_and_hashes() {
        assert_eq!(version("m5-test155"), Some((5, 155)));
        assert_eq!(version("m10-test2"), Some((10, 2)));
        assert_eq!(version("v1.0"), None);
        assert!(version("m6-test1") > version("m5-test999"));
        let dir = std::env::temp_dir().join(format!("glass-sha-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("abc.txt");
        std::fs::write(&f, b"abc").unwrap();
        assert_eq!(
            sha256_file(&f).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
