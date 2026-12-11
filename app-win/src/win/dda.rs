//! Monitor capture via DXGI Desktop Duplication (M3f), for the agent the
//! Glass service runs. Unlike Windows.Graphics.Capture it can show the lock
//! screen, the sign-in screen and UAC prompts: run as SYSTEM, it follows the
//! input desktop (`desktop::follow`) and starts again when Windows switches
//! (ACCESS_LOST). Each frame is copied into one texture of ours on the GPU
//! (no CPU copies, no allocation per frame) so the duplication frame can be
//! released at once.

use super::{d3d::Gpu, desktop, Res};
use windows::core::Interface;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIDevice, IDXGIFactory1, IDXGIOutput, IDXGIOutput1,
    IDXGIOutputDuplication, IDXGIResource, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT,
    DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_MOVE_RECT,
};
use windows::Win32::Graphics::Gdi::HMONITOR;

pub struct Dda {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    hmon: HMONITOR,
    dup: Option<IDXGIOutputDuplication>,
    copy: Option<ID3D11Texture2D>,
    size: (u32, u32),
    /// Timeout for the next acquire (set by `wait`, then 0 for the rest).
    next_timeout_ms: u32,
    /// Times Windows switched desktops (lock screen, UAC) during the session.
    pub switches: u64,
    /// The last frame's changed rectangles (m5-test145), and buffers for
    /// them (grown when a frame needs more, not per frame).
    pub change: Option<glass_core::screenchange::Change>,
    dirty: Vec<RECT>,
    moves: Vec<DXGI_OUTDUPL_MOVE_RECT>,
    /// This screen's taskbar (screen pixels), looked up once a second
    /// (m5-test148): changes inside it don't keep the GPU awake.
    taskbar: Option<glass_core::screenchange::Rect>,
    taskbar_at: Option<std::time::Instant>,
}

/// The outputs (screens) of `device`'s GPU as they are now. Not through the
/// device's own adapter object: DXGI keeps that adapter's screens as they
/// were when its factory was made, so a screen added since (the virtual
/// display, switched on after the service's helper started) is missing
/// there (QUIETPC22: the virtual display was on the RTX 4070, but a
/// helper-age device said it wasn't). A new factory, the same GPU by LUID.
fn outputs_now(device: &ID3D11Device) -> Res<Vec<IDXGIOutput>> {
    unsafe {
        let luid = device
            .cast::<IDXGIDevice>()?
            .GetAdapter()?
            .GetDesc()?
            .AdapterLuid;
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut i = 0;
        while let Ok(a) = factory.EnumAdapters1(i) {
            i += 1;
            let l = a.GetDesc1()?.AdapterLuid;
            if l.LowPart == luid.LowPart && l.HighPart == luid.HighPart {
                let mut outs = Vec::new();
                let mut j = 0;
                while let Ok(o) = a.EnumOutputs(j) {
                    j += 1;
                    outs.push(o);
                }
                return Ok(outs);
            }
        }
        Err("the encoding GPU isn't listed any more".into())
    }
}

/// The screen called `name` (`\.\DISPLAYn`) is an output of `device`'s
/// GPU: Desktop Duplication can capture it there.
pub fn on_gpu(device: &ID3D11Device, name: &str) -> bool {
    outputs_now(device).is_ok_and(|outs| {
        outs.iter().any(|o| unsafe {
            o.GetDesc().is_ok_and(|d| {
                let len = d.DeviceName.iter().position(|&c| c == 0).unwrap_or(32);
                String::from_utf16_lossy(&d.DeviceName[..len]).eq_ignore_ascii_case(name)
            })
        })
    })
}

fn duplicate(device: &ID3D11Device, hmon: HMONITOR) -> Res<IDXGIOutputDuplication> {
    unsafe {
        for out in outputs_now(device)? {
            if out.GetDesc()?.Monitor == hmon {
                return Ok(out.cast::<IDXGIOutput1>()?.DuplicateOutput(device)?);
            }
        }
        Err("this monitor isn't on the encoding GPU (Desktop Duplication needs that)".into())
    }
}

impl Dda {
    pub fn start(gpu: &Gpu, hmon: HMONITOR, size: (u32, u32)) -> Res<Self> {
        desktop::follow();
        let device = gpu.device.clone();
        let context = unsafe { device.GetImmediateContext()? };
        let dup = duplicate(&device, hmon)?;
        Ok(Self {
            device,
            context,
            hmon,
            dup: Some(dup),
            copy: None,
            size,
            next_timeout_ms: 0,
            switches: 0,
            change: None,
            dirty: Vec::new(),
            moves: Vec::new(),
            taskbar: None,
            taskbar_at: None,
        })
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    pub fn wait(&mut self, timeout_ms: u32) {
        self.next_timeout_ms = timeout_ms;
    }

    /// A fresh duplication: its first frame is the whole screen.
    pub fn refresh(&mut self) {
        self.dup = None;
        self.dup = duplicate(&self.device, self.hmon).ok();
    }

    /// Starts duplicating again on the current input desktop (after Windows
    /// switched to or from the lock screen / a UAC prompt).
    fn restart(&mut self) {
        self.dup = None;
        if desktop::follow() {
            self.switches += 1;
            desktop::bump();
        }
        self.dup = duplicate(&self.device, self.hmon).ok();
    }

    /// The next changed frame, if any (pointer-only updates are skipped:
    /// the pointer travels separately).
    pub fn next_frame(&mut self) -> Res<Option<(ID3D11Texture2D, (u32, u32))>> {
        let timeout = std::mem::take(&mut self.next_timeout_ms);
        if self.dup.is_none() {
            self.restart();
            if self.dup.is_none() {
                std::thread::sleep(std::time::Duration::from_millis(timeout.max(5) as u64));
                return Ok(None);
            }
        }
        let dup = self.dup.as_ref().unwrap();
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut res: Option<IDXGIResource> = None;
        match unsafe { dup.AcquireNextFrame(timeout, &mut info, &mut res) } {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                self.restart();
                return Ok(None);
            }
            Err(_) => {
                self.restart();
                return Ok(None);
            }
        }
        let out = (|| -> Res<Option<(ID3D11Texture2D, (u32, u32))>> {
            if info.LastPresentTime == 0 {
                return Ok(None); // only the pointer moved
            }
            let Some(res) = res else { return Ok(None) };
            if self
                .taskbar_at
                .is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(1))
            {
                self.taskbar = taskbar_on(self.hmon);
                self.taskbar_at = Some(std::time::Instant::now());
            }
            self.change = changed(dup, &info, &mut self.dirty, &mut self.moves, self.taskbar);
            let tex: ID3D11Texture2D = res.cast()?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { tex.GetDesc(&mut desc) };
            let size = (desc.Width, desc.Height);
            let fits = self.copy.as_ref().is_some_and(|c| {
                let mut d = D3D11_TEXTURE2D_DESC::default();
                unsafe { c.GetDesc(&mut d) };
                (d.Width, d.Height, d.Format) == (desc.Width, desc.Height, desc.Format)
            });
            if !fits {
                // First frame, or the size changed: a texture to copy into.
                let mine = D3D11_TEXTURE2D_DESC {
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                    MipLevels: 1,
                    ArraySize: 1,
                    ..desc
                };
                let mut t = None;
                unsafe { self.device.CreateTexture2D(&mine, None, Some(&mut t))? };
                self.copy = t;
            }
            let copy = self.copy.clone().ok_or("no capture texture")?;
            unsafe { self.context.CopyResource(&copy, &tex) };
            Ok(Some((copy, size)))
        })();
        unsafe {
            let _ = dup.ReleaseFrame();
        }
        out
    }
}

/// The frame's changed area from its move and dirty rectangles (`None` if
/// Windows gave none).
fn changed(
    dup: &IDXGIOutputDuplication,
    info: &DXGI_OUTDUPL_FRAME_INFO,
    dirty: &mut Vec<RECT>,
    moves: &mut Vec<DXGI_OUTDUPL_MOVE_RECT>,
    taskbar: Option<glass_core::screenchange::Rect>,
) -> Option<glass_core::screenchange::Change> {
    use glass_core::screenchange::{Change, Rect};
    let size = info.TotalMetadataBufferSize as usize;
    if size == 0 {
        return None;
    }
    // Room for the whole metadata as either kind (grows rarely).
    let want_d = size / std::mem::size_of::<RECT>() + 1;
    if dirty.len() < want_d {
        dirty.resize(want_d, RECT::default());
    }
    let want_m = size / std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>() + 1;
    if moves.len() < want_m {
        moves.resize(want_m, DXGI_OUTDUPL_MOVE_RECT::default());
    }
    let mut c = Change::default();
    let mut got = 0u32;
    let mb = (moves.len() * std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>()) as u32;
    if unsafe { dup.GetFrameMoveRects(mb, moves.as_mut_ptr(), &mut got) }.is_ok() {
        let n = got as usize / std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>();
        for m in &moves[..n.min(moves.len())] {
            let d = m.DestinationRect;
            c.add_except(
                Rect {
                    l: d.left,
                    t: d.top,
                    r: d.right,
                    b: d.bottom,
                },
                taskbar,
            );
        }
    }
    let db = (dirty.len() * std::mem::size_of::<RECT>()) as u32;
    if unsafe { dup.GetFrameDirtyRects(db, dirty.as_mut_ptr(), &mut got) }.is_ok() {
        let n = got as usize / std::mem::size_of::<RECT>();
        for d in &dirty[..n.min(dirty.len())] {
            c.add_except(
                Rect {
                    l: d.left,
                    t: d.top,
                    r: d.right,
                    b: d.bottom,
                },
                taskbar,
            );
        }
    }
    Some(c)
}

/// The taskbar on `hmon`, in that screen's pixels (`None`: none there, or
/// it's hidden). The main one or a secondary screen's, wherever it sits.
fn taskbar_on(hmon: HMONITOR) -> Option<glass_core::screenchange::Rect> {
    use windows::core::w;
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONULL,
    };
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowExW, GetWindowRect, IsWindowVisible};
    unsafe {
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(hmon, &mut mi).as_bool() {
            return None;
        }
        let m = mi.rcMonitor;
        for class in [w!("Shell_TrayWnd"), w!("Shell_SecondaryTrayWnd")] {
            let mut after = None;
            while let Ok(h) = FindWindowExW(None, after, class, None) {
                after = Some(h);
                if MonitorFromWindow(h, MONITOR_DEFAULTTONULL) != hmon
                    || !IsWindowVisible(h).as_bool()
                {
                    continue;
                }
                let mut r = RECT::default();
                if GetWindowRect(h, &mut r).is_ok() {
                    return Some(glass_core::screenchange::Rect {
                        l: r.left - m.left,
                        t: r.top - m.top,
                        r: r.right - m.left,
                        b: r.bottom - m.top,
                    });
                }
            }
        }
        None
    }
}
