//! The NVIDIA GPU's clocks and power state during a host session, for the
//! results (nvml.dll, loaded at run time; nothing if it isn't there). A
//! thread of its own samples every 0.5 s, off the encode path. To tell a
//! slow encoder from a GPU left at low clocks: QUIETPC's RTX 2060 took
//! 7.7 ms in NVENC and 4.6 ms waiting for three copies (m5-test122),
//! against 1.9 / 0.5 ms on QUIETPC22.
// LATER(M5): the first NVIDIA GPU, not necessarily the one encoding (fine
// with one GPU; match the D3D11 adapter's LUID/PCI bus if it matters).

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows::core::{s, w};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

type Dev = *mut c_void;
type Init = unsafe extern "C" fn() -> i32;
type Handle = unsafe extern "C" fn(u32, *mut Dev) -> i32;
type Clock = unsafe extern "C" fn(Dev, u32, *mut u32) -> i32;
type PState = unsafe extern "C" fn(Dev, *mut u32) -> i32;
type EncUtil = unsafe extern "C" fn(Dev, *mut u32, *mut u32) -> i32;
type Name = unsafe extern "C" fn(Dev, *mut u8, u32) -> i32;
type Temp = unsafe extern "C" fn(Dev, u32, *mut u32) -> i32;
type OneU32 = unsafe extern "C" fn(Dev, *mut u32) -> i32;

const CLOCK_GRAPHICS: u32 = 0;
const CLOCK_MEM: u32 = 2;
const CLOCK_VIDEO: u32 = 3;

#[derive(Default)]
struct Samples {
    graphics: Vec<u32>,
    video: Vec<u32>,
    mem: Vec<u32>,
    enc_busy: Vec<u32>,
    /// °C, mW, fan % (m5-test142: the cost of keeping the GPU awake).
    temp: Vec<u32>,
    power_mw: Vec<u32>,
    fan: Vec<u32>,
    /// Samples per performance state P0..P15.
    pstates: [u32; 16],
}

pub struct Sampler {
    name: String,
    stop: Arc<AtomicBool>,
    data: Arc<Mutex<Samples>>,
}

struct Dev2(Dev);
// SAFETY: an NVML device handle is usable from any thread.
unsafe impl Send for Dev2 {}

impl Sampler {
    /// Starts sampling, or None without an NVIDIA GPU / NVML.
    #[allow(clippy::missing_transmute_annotations)] // each target type is the binding's
    pub fn start() -> Option<Self> {
        unsafe {
            let lib = LoadLibraryW(w!("nvml.dll")).ok()?;
            macro_rules! f {
                ($name:literal) => {
                    std::mem::transmute(GetProcAddress(lib, s!($name))?)
                };
            }
            let init: Init = f!("nvmlInit_v2");
            let handle: Handle = f!("nvmlDeviceGetHandleByIndex_v2");
            let clock: Clock = f!("nvmlDeviceGetClockInfo");
            let pstate: PState = f!("nvmlDeviceGetPerformanceState");
            let enc: EncUtil = f!("nvmlDeviceGetEncoderUtilization");
            let name_of: Name = f!("nvmlDeviceGetName");
            // Not every card or driver has these: optional.
            let temp: Option<Temp> =
                GetProcAddress(lib, s!("nvmlDeviceGetTemperature")).map(|p| std::mem::transmute(p));
            let power: Option<OneU32> =
                GetProcAddress(lib, s!("nvmlDeviceGetPowerUsage")).map(|p| std::mem::transmute(p));
            let fan: Option<OneU32> =
                GetProcAddress(lib, s!("nvmlDeviceGetFanSpeed")).map(|p| std::mem::transmute(p));
            if init() != 0 {
                return None;
            }
            let mut dev: Dev = std::ptr::null_mut();
            if handle(0, &mut dev) != 0 {
                return None;
            }
            let mut buf = [0u8; 96];
            let name = if name_of(dev, buf.as_mut_ptr(), buf.len() as u32) == 0 {
                let n = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
                String::from_utf8_lossy(&buf[..n]).into_owned()
            } else {
                "NVIDIA GPU".into()
            };
            let stop = Arc::new(AtomicBool::new(false));
            let data = Arc::new(Mutex::new(Samples::default()));
            let (st, d, dv) = (stop.clone(), data.clone(), Dev2(dev));
            std::thread::Builder::new()
                .name("gpu clocks".into())
                .spawn(move || {
                    let dv = dv;
                    while !st.load(Ordering::Relaxed) {
                        let (mut g, mut v, mut m, mut p, mut u, mut per) = (0, 0, 0, 0, 0, 0);
                        let ok_g = clock(dv.0, CLOCK_GRAPHICS, &mut g) == 0;
                        let ok_v = clock(dv.0, CLOCK_VIDEO, &mut v) == 0;
                        let ok_m = clock(dv.0, CLOCK_MEM, &mut m) == 0;
                        let ok_p = pstate(dv.0, &mut p) == 0;
                        let ok_u = enc(dv.0, &mut u, &mut per) == 0;
                        let (mut t, mut w, mut fs) = (0, 0, 0);
                        let ok_t = temp.is_some_and(|f| f(dv.0, 0, &mut t) == 0);
                        let ok_w = power.is_some_and(|f| f(dv.0, &mut w) == 0);
                        let ok_f = fan.is_some_and(|f| f(dv.0, &mut fs) == 0);
                        if let Ok(mut s) = d.lock() {
                            if s.graphics.len() < 20_000 {
                                if ok_g {
                                    s.graphics.push(g);
                                }
                                if ok_v {
                                    s.video.push(v);
                                }
                                if ok_m {
                                    s.mem.push(m);
                                }
                                if ok_u {
                                    s.enc_busy.push(u);
                                }
                                if ok_t {
                                    s.temp.push(t);
                                }
                                if ok_w {
                                    s.power_mw.push(w / 1000);
                                }
                                if ok_f {
                                    s.fan.push(fs);
                                }
                                if ok_p && p < 16 {
                                    s.pstates[p as usize] += 1;
                                }
                            }
                        }
                        std::thread::sleep(Duration::from_millis(500));
                    }
                })
                .ok()?;
            Some(Self { name, stop, data })
        }
    }

    /// One results line.
    pub fn line(&self) -> String {
        let Ok(s) = self.data.lock() else {
            return String::new();
        };
        fn p50(v: &[u32], unit: &str) -> String {
            if v.is_empty() {
                return "?".into();
            }
            let mut v = v.to_vec();
            v.sort_unstable();
            format!("p50 {}{unit} (lowest {}{unit})", v[v.len() / 2], v[0])
        }
        fn high(v: &[u32], unit: &str) -> String {
            if v.is_empty() {
                return "?".into();
            }
            let mut v = v.to_vec();
            v.sort_unstable();
            format!(
                "p50 {}{unit} (highest {}{unit})",
                v[v.len() / 2],
                v[v.len() - 1]
            )
        }
        let total: u32 = s.pstates.iter().sum();
        let states = s
            .pstates
            .iter()
            .enumerate()
            .filter(|(_, &n)| n > 0)
            .map(|(i, &n)| format!("P{i} {:.0}%", n as f64 * 100.0 / total.max(1) as f64))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "  GPU during the session ({}, every 0.5 s, n={}): graphics clock {}, video (NVENC) clock {}, memory clock {} | power state {} | encoder busy {} | temperature {}, power {}, fan {}",
            self.name,
            s.graphics.len(),
            p50(&s.graphics, " MHz"),
            p50(&s.video, " MHz"),
            p50(&s.mem, " MHz"),
            if states.is_empty() { "?".into() } else { states },
            p50(&s.enc_busy, "%"),
            high(&s.temp, " C"),
            high(&s.power_mw, " W"),
            high(&s.fan, "%"),
        )
    }
}

impl Drop for Sampler {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// The `TUNE_GPU_AWAKE` trial (m5-test141): while a session runs, a little
/// steady work on the encoding GPU (its own D3D11 device, off the encode
/// path), so it stays at working clocks between changes. QUIETPC's RTX
/// 2060 (no monitor) sat at 300 MHz / P8 through still moments: each
/// scroll then started on a sleeping GPU (Edge's first frames 60-90 ms
/// apart). `level`: 16 MB texture copies every 4 ms. No driver or Windows
/// setting is changed; it stops with the session.
///
/// Since m5-test142 it's automatic by default (`TUNE_GPU_AWAKE` 1 or
/// unset): awake at [`AUTO_LEVEL`] while the session is in use (input, or
/// a frame of [`AUTO_BIG_FRAME`] or more, in the last [`AUTO_IDLE_US`]),
/// idle after. 0 off; 2 or more: that level all the time.
///
/// m5-test143: level 16, not 64. On QUIETPC all of 16..64 held P0, with
/// the same gains (typing p50 23-28 ms, against 38-44 off), but 64 drew
/// ~100 W (fan 45 %) and 16 48 W (fan 29 %); idle is 14 W, fan 0 %.
/// m5-test144: 12, the lowest fully awake (P0 99 %, ~41 W, StarDesk
/// ~34 W); 6-10 left it half awake and scrolling worse (QUIETPC,
/// 2026-12-11, nothing else connected).
/// And only big changes count: in m5-test142 a quiet session (no input)
/// stayed awake for good, its screen changing ~6 times a second in small
/// ways (a caret, a clock).
pub const AUTO_LEVEL: u32 = 12;
/// m5-test145: with the capture's changed rectangles, a frame counts as use
/// when it changes at least this many thousandths of the screen (0.5 %,
/// ~134x134 px at 2560x1440): not a caret or a tray icon, but a small
/// video or a scroll. [`AUTO_BIG_FRAME`] is the rule only without them.
pub const AUTO_AREA_PERMILLE: u32 = 5;
pub const AUTO_IDLE_US: u64 = 30_000_000;
/// Encoded bytes of a frame that counts as use: a scroll, a video or a
/// new window, not a caret or a clock.
pub const AUTO_BIG_FRAME: usize = 20_000;

/// The level for setting `value` (`None`: unset) given when the session
/// was last in use.
#[cfg(test)]
fn level_for(value: Option<u32>, now_us: u64, last_active_us: u64) -> u32 {
    level_with(value, None, None, now_us, last_active_us)
}

/// [`level_for`] with the automatic mode's level and idle time (settings
/// `awakelevel`, `awakeidle` seconds, m5-test144; `None`: the defaults).
pub fn level_with(
    value: Option<u32>,
    auto_level: Option<u32>,
    idle_s: Option<u32>,
    now_us: u64,
    last_active_us: u64,
) -> u32 {
    let idle_us = idle_s.map_or(AUTO_IDLE_US, |s| s as u64 * 1_000_000);
    match value.unwrap_or(1) {
        0 => 0,
        1 => {
            if now_us.saturating_sub(last_active_us) < idle_us {
                auto_level.unwrap_or(AUTO_LEVEL)
            } else {
                0
            }
        }
        n => n,
    }
}

pub struct Awake {
    stop: Arc<AtomicBool>,
    pub level: u32,
}

impl Awake {
    pub fn start(level: u32) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        let _ = std::thread::Builder::new()
            .name("glass-gpu-awake".into())
            .spawn(move || {
                let _ = awake_loop(level, &s);
            });
        Self { stop, level }
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn awake_loop(level: u32, stop: &AtomicBool) -> Result<(), Box<dyn std::error::Error>> {
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
    let gpu = super::d3d::Gpu::new_nvidia()?;
    let desc = D3D11_TEXTURE2D_DESC {
        Width: 2048,
        Height: 2048,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let (mut a, mut b) = (None, None);
    // SAFETY: this thread's own device and context.
    unsafe {
        gpu.device.CreateTexture2D(&desc, None, Some(&mut a))?;
        gpu.device.CreateTexture2D(&desc, None, Some(&mut b))?;
        let (a, b) = (a.ok_or("no texture")?, b.ok_or("no texture")?);
        let ctx = gpu.device.GetImmediateContext()?;
        let _timer = super::FineTimer::new();
        while !stop.load(Ordering::Relaxed) {
            for i in 0..level.min(64) {
                if i % 2 == 0 {
                    ctx.CopyResource(&b, &a);
                } else {
                    ctx.CopyResource(&a, &b);
                }
            }
            ctx.Flush();
            std::thread::sleep(Duration::from_millis(4));
        }
    }
    Ok(())
}

#[cfg(test)]
mod awake_tests {
    use super::*;

    #[test]
    fn automatic_while_in_use() {
        let t = 100_000_000;
        assert_eq!(level_for(None, t, t - 1_000_000), AUTO_LEVEL);
        assert_eq!(level_for(Some(1), t, t - AUTO_IDLE_US - 1), 0);
        assert_eq!(level_for(None, t, t - AUTO_IDLE_US - 1), 0);
        assert_eq!(level_for(Some(0), t, t), 0);
        assert_eq!(level_for(Some(16), t, 0), 16);
        assert_eq!(level_with(None, Some(12), Some(5), t, t - 1_000_000), 12);
        assert_eq!(level_with(None, Some(12), Some(5), t, t - 6_000_000), 0);
    }
}
