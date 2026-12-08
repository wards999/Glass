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

const CLOCK_GRAPHICS: u32 = 0;
const CLOCK_MEM: u32 = 2;
const CLOCK_VIDEO: u32 = 3;

#[derive(Default)]
struct Samples {
    graphics: Vec<u32>,
    video: Vec<u32>,
    mem: Vec<u32>,
    enc_busy: Vec<u32>,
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
            "  GPU during the session ({}, every 0.5 s, n={}): graphics clock {}, video (NVENC) clock {}, memory clock {} | power state {} | encoder busy {}",
            self.name,
            s.graphics.len(),
            p50(&s.graphics, " MHz"),
            p50(&s.video, " MHz"),
            p50(&s.mem, " MHz"),
            if states.is_empty() { "?".into() } else { states },
            p50(&s.enc_busy, "%"),
        )
    }
}

impl Drop for Sampler {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}
