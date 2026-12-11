//! The photo test's pictures (ADR 0042), made on the host: Windows' own
//! wallpapers (`Tune` 18 = 1), or detailed 2700x1800 JPEGs drawn here
//! (= 2), as hard to compress as a detailed photo: ridged texture from
//! 400 px down to 2 px, plus grain. Nothing is downloaded.
//! With 3, also the browser test's page (m5-test140): text and those
//! photos, `%PUBLIC%\Glass\page\index.html`.

use std::path::{Path, PathBuf};

/// Where the viewer opens them: `%PUBLIC%\Glass\photos` (wallpapers) or
/// `%PUBLIC%\Glass\photos-detail`, readable by every user whichever account
/// the host runs as.
fn folder(detail: bool) -> Option<PathBuf> {
    let public = std::env::var_os("PUBLIC")?;
    let name = if detail { "photos-detail" } else { "photos" };
    Some(PathBuf::from(public).join("Glass").join(name))
}

pub fn prepare(kind: u32) {
    let Some(dir) = folder(kind >= 2) else {
        return;
    };
    let _ = std::fs::create_dir_all(&dir);
    if kind >= 2 {
        detailed(&dir);
    } else {
        wallpapers(&dir);
    }
    if kind == 3 {
        if let Some(page) = dir.parent().map(|d| d.join("page")) {
            let _ = std::fs::create_dir_all(&page);
            let _ = std::fs::write(page.join("index.html"), page_html());
        }
    }
}

/// A long article: headings, paragraphs of small text, and a detailed
/// photo every screen or so, as a news or blog page. The same each time.
fn page_html() -> String {
    const WORDS: &[&str] = &[
        "the",
        "remote",
        "screen",
        "glass",
        "picture",
        "sharp",
        "frame",
        "moves",
        "while",
        "network",
        "quietly",
        "every",
        "detail",
        "text",
        "should",
        "stay",
        "clear",
        "and",
        "smooth",
        "scrolling",
        "through",
        "a",
        "long",
        "page",
        "of",
        "photos",
        "with",
        "small",
        "letters",
        "under",
        "them",
        "before",
        "after",
        "nothing",
        "blurs",
        "when",
        "it",
        "stops",
        "colour",
        "light",
        "street",
        "river",
        "mountain",
        "evening",
        "window",
    ];
    let mut h = 0x9e37_79b9u32;
    let mut word = || {
        h ^= h << 13;
        h ^= h >> 17;
        h ^= h << 5;
        WORDS[h as usize % WORDS.len()]
    };
    let mut out = String::from(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>Glass browser test</title>\
         <style>body{margin:0 auto;max-width:1100px;padding:24px;font:15px/1.5 Segoe UI,Arial,sans-serif;\
         color:#222;background:#fff}h2{font-size:22px;margin:28px 0 8px}img{width:100%;height:auto;\
         display:block;margin:12px 0}p{margin:0 0 12px}.cap{font-size:12px;color:#666}</style>\
         </head><body><h1>Glass browser test</h1>",
    );
    for section in 0..24u32 {
        out.push_str(&format!(
            "<h2>Section {} {} {}</h2>",
            section + 1,
            word(),
            word()
        ));
        for _ in 0..3 {
            out.push_str("<p>");
            for i in 0..90 {
                if i > 0 {
                    out.push(' ');
                }
                out.push_str(word());
            }
            out.push_str(".</p>");
        }
        out.push_str(&format!(
            "<img src=\"../photos-detail/p{:02}.jpg\"><p class=\"cap\">Photo {} of the {} {}.</p>",
            section % COUNT + 1,
            section + 1,
            word(),
            word()
        ));
    }
    out.push_str("</body></html>");
    out
}

fn wallpapers(dir: &Path) {
    let web =
        PathBuf::from(std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into())).join("Web");
    let mut found: Vec<(PathBuf, u64)> = Vec::new();
    let mut stack = vec![(web, 0)];
    while let Some((d, depth)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            let name = p.to_string_lossy().to_lowercase();
            if p.is_dir() {
                // The 4K folder holds one photo at many sizes.
                if depth < 4 && !name.ends_with("\\4k") {
                    stack.push((p, depth + 1));
                }
            } else if name.ends_with(".jpg") {
                let size = e.metadata().map(|m| m.len()).unwrap_or(0);
                if size >= 150_000 && !found.iter().any(|f| f.1 == size) {
                    found.push((p, size));
                }
            }
        }
    }
    found.sort();
    for (i, (p, _)) in found.iter().take(8).enumerate() {
        let _ = std::fs::copy(p, dir.join(format!("p{:02}.jpg", i + 1)));
    }
}

const W: u32 = 2700;
const H: u32 = 1800;
const COUNT: u32 = 8;

/// Made once: kept for later runs (same pictures each time).
fn detailed(dir: &Path) {
    if dir.join(format!("p{COUNT:02}.jpg")).exists() {
        return;
    }
    std::thread::scope(|s| {
        for n in 1..=COUNT {
            s.spawn(move || {
                let px = draw(n);
                let tmp = dir.join(format!("p{n:02}.tmp"));
                if save_jpeg(&tmp, &px).is_ok() {
                    let _ = std::fs::rename(&tmp, dir.join(format!("p{n:02}.jpg")));
                } else {
                    let _ = std::fs::remove_file(&tmp);
                }
            });
        }
    });
}

fn hash(x: i32, y: i32, seed: u32) -> f32 {
    let mut h = (x as u32).wrapping_mul(0x8da6_b343)
        ^ (y as u32).wrapping_mul(0xd816_3841)
        ^ seed.wrapping_mul(0xcb1a_b31f);
    h ^= h >> 13;
    h = h.wrapping_mul(0x5bd1_e995);
    h ^= h >> 15;
    (h & 0xffff) as f32 / 65535.0
}

/// Smooth value noise at `scale` px.
fn noise(x: f32, y: f32, scale: f32, seed: u32) -> f32 {
    let (fx, fy) = (x / scale, y / scale);
    let (ix, iy) = (fx.floor() as i32, fy.floor() as i32);
    let (tx, ty) = (fx - ix as f32, fy - iy as f32);
    let (sx, sy) = (tx * tx * (3.0 - 2.0 * tx), ty * ty * (3.0 - 2.0 * ty));
    let a = hash(ix, iy, seed);
    let b = hash(ix + 1, iy, seed);
    let c = hash(ix, iy + 1, seed);
    let d = hash(ix + 1, iy + 1, seed);
    let top = a + (b - a) * sx;
    let bottom = c + (d - c) * sx;
    top + (bottom - top) * sy
}

/// BGR, `W` x `H`.
fn draw(n: u32) -> Vec<u8> {
    let mut px = vec![0u8; (W * H * 3) as usize];
    let seed = n * 7919;
    for y in 0..H {
        for x in 0..W {
            let (fx, fy) = (x as f32, y as f32);
            // Mid-tone shapes, hard-edged objects on them, and ridged
            // texture from 48 px down to 2 px everywhere (leaves, rock,
            // fabric), plus grain: detail across the whole picture.
            let base = 0.3 + 0.4 * noise(fx, fy, 320.0, seed);
            let edge = if noise(fx, fy, 140.0, seed + 50) > 0.56 {
                0.18
            } else {
                0.0
            };
            let mut detail = 0.0;
            let mut amp = 0.16;
            let mut scale = 48.0;
            for o in 0..7 {
                let r = 1.0 - (noise(fx, fy, scale, seed + o) * 2.0 - 1.0).abs();
                detail += (r * r - 0.45) * amp;
                amp *= 0.97;
                scale *= 0.55;
            }
            let hue = noise(fx, fy, 600.0, seed + 99);
            let grain = hash(x as i32, y as i32, seed + 7) - 0.5;
            let l = (base + edge + detail + grain * 0.1).clamp(0.0, 1.0);
            let r = l * (0.55 + 0.45 * hue);
            let g = l * (0.75 + 0.25 * (1.0 - hue));
            let b = l * (0.45 + 0.55 * (1.0 - hue) * (1.0 - hue));
            let i = ((y * W + x) * 3) as usize;
            px[i] = (b * 255.0) as u8;
            px[i + 1] = (g * 255.0) as u8;
            px[i + 2] = (r * 255.0) as u8;
        }
    }
    px
}

/// Windows' own JPEG encoder (WIC), at its default quality (0.9).
fn save_jpeg(path: &Path, bgr: &[u8]) -> windows::core::Result<()> {
    use windows::core::HSTRING;
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::*;
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let f: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let stream = f.CreateStream()?;
        stream.InitializeFromFilename(&HSTRING::from(path.as_os_str()), 0x4000_0000)?;
        let enc = f.CreateEncoder(&GUID_ContainerFormatJpeg, std::ptr::null())?;
        enc.Initialize(&stream, WICBitmapEncoderNoCache)?;
        let mut frame = None;
        let mut props = None;
        enc.CreateNewFrame(&mut frame, &mut props)?;
        let frame = frame.ok_or_else(windows::core::Error::empty)?;
        frame.Initialize(props.as_ref())?;
        frame.SetSize(W, H)?;
        let mut fmt = GUID_WICPixelFormat24bppBGR;
        frame.SetPixelFormat(&mut fmt)?;
        frame.WritePixels(H, W * 3, bgr)?;
        frame.Commit()?;
        enc.Commit()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    /// A detailed picture is made and saved as a JPEG of a sensible size
    /// (detailed: 2 MB or more at quality 0.9, as a detailed photo).
    #[test]
    fn detailed_photo_saves() {
        let px = super::draw(1);
        let p = std::env::temp_dir().join("glass-photo-test.jpg");
        super::save_jpeg(&p, &px).unwrap();
        let len = std::fs::metadata(&p).unwrap().len();
        let _ = std::fs::remove_file(&p);
        assert!(len > 2_000_000, "{len} bytes");
    }
}
