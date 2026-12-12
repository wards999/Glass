//! The host's sound (M4b, ADR 0025): WASAPI loopback of the default output
//! device, 48 kHz stereo float (Windows converts from the device's own
//! format), in 10 ms frames to the session's `AudioOut`.
//!
//! - Frames follow the device's clock while sound plays. When nothing
//!   plays, Windows delivers nothing, so silence frames go out on a 10 ms
//!   clock instead and the viewer's buffer never runs dry.
//! - While being viewed, the PC's own speakers are muted, and restored at
//!   the end (the user's rule: sound goes to the viewer only). Loopback
//!   still hears it on most devices, since Windows mutes after the mix it
//!   captures; `MUTE_OK` reports whether it did here.
//!
//! - The service's sessions (M4b step 4): the clipboard helper, in the
//!   signed-in user's session, captures and passes the frames to the
//!   service over its pipe (`helper.rs`, `broker.rs`).

use glass_core::audio::FRAME_LEN;
use glass_core::clock;
use glass_core::net::AudioOut;
use glass_core::protocol::{SOUND_MODE_HOST, SOUND_MODE_VIEWER, TUNE_SOUND_PRIO, TUNE_TEST_SOUND};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
};

/// What the capture did, for the host's results.
#[derive(Default)]
pub struct SoundCounters {
    pub frames: AtomicU64,
    pub silent_frames: AtomicU64,
    /// The speakers were muted for the session (and restored).
    pub muted: AtomicBool,
    /// Frames not sent: the viewer had the sound off (v21).
    pub off_frames: AtomicU64,
    /// Played on this PC's speakers for a while (the viewer's choice).
    pub played_here: AtomicBool,
    /// From a frame's last sample (the device's own capture time) to
    /// handing it on (µs): sum, count, worst.
    pub handover_sum_us: AtomicU64,
    pub handover_n: AtomicU64,
    pub handover_max_us: AtomicU64,
    /// While sound played: waits of over 30 ms for Windows' next packet
    /// (it normally comes every 10 ms), and the longest (µs).
    pub stalls: AtomicU64,
    pub stall_max_us: AtomicU64,
    /// The capture thread ran in the "Pro Audio" class (`TUNE_SOUND_PRIO`).
    pub prio: AtomicBool,
    /// The output captured (its name in Windows' sound settings).
    pub device: std::sync::Mutex<String>,
    pub error: std::sync::Mutex<Option<String>>,
}

/// In the sound mode the service sends its helper: the capture thread's
/// "Pro Audio" class (`TUNE_SOUND_PRIO`, the default) is on.
pub const PRIO_BIT: u8 = 0x80;
/// ... and the scorecard's test tone plays (`TUNE_TEST_SOUND`).
pub const TONE_BIT: u8 = 0x40;

/// Where the frames go: the session itself, or the service's pipe.
pub trait Sink: Send + 'static {
    /// One 10 ms frame captured at `capture_ts_us`.
    fn send(&self, pcm: &[f32], capture_ts_us: u64) -> bool;
    /// False once nobody takes frames any more.
    fn connected(&self) -> bool;
    /// Where the viewer wants the sound (`protocol::SOUND_*`, v21).
    fn mode(&self) -> u8 {
        SOUND_MODE_VIEWER
    }
    /// The capture thread runs in Windows' "Pro Audio" class (the default
    /// for the session's own sink; the service's pipe passes the broker's).
    fn priority(&self) -> bool {
        false
    }
    /// Play the scorecard's test tone on this PC's output meanwhile.
    fn tone(&self) -> bool {
        false
    }
}

impl Sink for AudioOut {
    fn send(&self, pcm: &[f32], capture_ts_us: u64) -> bool {
        AudioOut::send(self, pcm, capture_ts_us)
    }
    fn connected(&self) -> bool {
        AudioOut::connected(self)
    }
    fn mode(&self) -> u8 {
        AudioOut::mode(self)
    }
    fn priority(&self) -> bool {
        self.tuned(TUNE_SOUND_PRIO) != Some(0)
    }
    fn tone(&self) -> bool {
        self.tuned(TUNE_TEST_SOUND) == Some(1)
    }
}

/// The scorecard's test tone (m5-test140): a quiet 440 Hz sine played on
/// the default output, which the loopback capture then hears as it would a
/// video's sound (the speakers are muted meanwhile, as for any session).
struct Tone {
    stop: Arc<AtomicBool>,
    _player: super::play::Player,
}

impl Tone {
    fn start() -> Self {
        let ring = Arc::new(glass_core::audio::PcmRing::new(48_000));
        let gain = Arc::new(std::sync::atomic::AtomicU32::new(1.0f32.to_bits()));
        let player = super::play::Player::start(ring.clone(), gain, false);
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        let _ = std::thread::Builder::new()
            .name("glass-tone".into())
            .spawn(move || {
                let mut block = [0f32; 960]; // 10 ms, stereo
                let mut n = 0u64;
                while !s.load(Ordering::Relaxed) {
                    // ~60 ms queued ahead of the device.
                    while ring.level() < 5_760 {
                        for f in block.chunks_mut(2) {
                            let v =
                                (n as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.1;
                            f[0] = v;
                            f[1] = v;
                            n = (n + 1) % 48_000;
                        }
                        ring.write(&block);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            });
        Self {
            stop,
            _player: player,
        }
    }
}

impl Drop for Tone {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Captures until dropped.
pub struct Capture {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    pub counters: Arc<SoundCounters>,
}

impl Capture {
    /// `mute`: silence this PC's speakers while capturing.
    pub fn start(out: impl Sink, mute: bool) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let counters = Arc::new(SoundCounters::default());
        let (s, c) = (stop.clone(), counters.clone());
        let thread = std::thread::Builder::new()
            .name("glass-sound".into())
            .spawn(move || {
                // SAFETY: COM for this thread only.
                let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
                // The loop sleeps 2 ms: at Windows' default 15.6 ms tick the
                // service's sound helper (its own process, so not covered by
                // the host's timer) handed frames on in bursts, and the
                // viewer ran dry 93 times in 6 min (m5-test73, QUIETPC).
                let _timer = super::FineTimer::new();
                if let Err(e) = run(&out, mute, &s, &c) {
                    *c.error.lock().unwrap_or_else(|e| e.into_inner()) = Some(e);
                }
                unsafe { CoUninitialize() };
            })
            .ok();
        Self {
            stop,
            thread,
            counters,
        }
    }

    /// Stops capturing and waits until the speakers are back; the counters
    /// stay readable.
    pub fn finish(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }

    /// The results line.
    pub fn line(&self) -> String {
        let c = &self.counters;
        let err = c.error.lock().unwrap_or_else(|e| e.into_inner()).clone();
        match err {
            Some(e) => format!("sound (M4b): not captured: {e}"),
            None => {
                let l = |a: &AtomicU64| a.load(Ordering::Relaxed);
                let off = match l(&c.off_frames) {
                    0 => String::new(),
                    n => format!(", {n} not sent (sound off on the viewer)"),
                };
                let n = l(&c.handover_n).max(1);
                let device = c.device.lock().unwrap_or_else(|e| e.into_inner()).clone();
                format!(
                    "sound (M4b): {} frames sent ({} silent){off} | handed on {:.1} ms after a frame's last sample (worst {:.1}) | Windows' packets late (over 30 ms apart while playing) {} times, longest {:.0} ms | from \"{device}\"{} | this PC's speakers {}{}",
                    l(&c.frames),
                    l(&c.silent_frames),
                    l(&c.handover_sum_us) as f64 / n as f64 / 1e3,
                    l(&c.handover_max_us) as f64 / 1e3,
                    l(&c.stalls),
                    l(&c.stall_max_us) as f64 / 1e3,
                    if c.prio.load(Ordering::Relaxed) {
                        " | capture thread in the Pro Audio class"
                    } else {
                        " | capture thread at normal priority (soundprio=0, or Windows refused)"
                    },
                    if c.muted.load(Ordering::Relaxed) {
                        "muted during the session"
                    } else {
                        "left as they were"
                    },
                    if c.played_here.load(Ordering::Relaxed) {
                        ", played here while the viewer had its sound off"
                    } else {
                        ""
                    }
                )
            }
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Mutes the device's output and restores what it was when dropped.
struct Muted(IAudioEndpointVolume, windows::core::BOOL);

impl Drop for Muted {
    fn drop(&mut self) {
        // SAFETY: the endpoint this struct muted.
        unsafe {
            let _ = self.0.SetMute(self.1.as_bool(), std::ptr::null());
        }
    }
}

fn e(what: &'static str) -> impl Fn(windows::core::Error) -> String {
    move |err| format!("{what}: {err}")
}

/// Mutes `dev`'s output now (restored when the result is dropped).
///
/// # Safety
/// COM is initialised on this thread.
unsafe fn mute_now(dev: &IMMDevice, c: &SoundCounters) -> Option<Muted> {
    let v = dev
        .Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None)
        .ok()?;
    let was = v.GetMute().ok()?;
    v.SetMute(true, std::ptr::null()).ok()?;
    c.muted.store(true, Ordering::Relaxed);
    Some(Muted(v, was))
}

fn run(out: &impl Sink, mute: bool, stop: &AtomicBool, c: &SoundCounters) -> Result<(), String> {
    // SAFETY: plain WASAPI calls on this thread's COM objects; buffers are
    // read only between GetBuffer and ReleaseBuffer, for the frames given.
    unsafe {
        let en: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(e("devices"))?;
        let dev = en
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .map_err(e("no output device"))?;
        *c.device.lock().unwrap_or_else(|e| e.into_inner()) = device_name(&dev);
        let client: IAudioClient = dev.Activate(CLSCTX_ALL, None).map_err(e("audio client"))?;
        let fmt = WAVEFORMATEX {
            wFormatTag: 3, // WAVE_FORMAT_IEEE_FLOAT
            nChannels: 2,
            nSamplesPerSec: 48_000,
            nAvgBytesPerSec: 48_000 * 8,
            nBlockAlign: 8,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                200_000, // 20 ms
                0,
                &fmt,
                None,
            )
            .map_err(e("loopback"))?;
        let cap: IAudioCaptureClient = client.GetService().map_err(e("capture"))?;
        let mut muted = if mute { mute_now(&dev, c) } else { None };
        client.Start().map_err(e("start"))?;

        // Interleaved stereo waiting to fill a frame.
        let mut fifo: Vec<f32> = Vec::with_capacity(FRAME_LEN * 8);
        // When the fifo's first sample was captured (µs, `clock` base).
        let mut fifo_ts = 0u64;
        let silence = [0f32; FRAME_LEN];
        let mut last_data = clock::now_us();
        let mut next_silence = last_data;
        // The "Pro Audio" class while the trial asks for it (avrt's handle).
        let mut mmcss: Option<windows::Win32::Foundation::HANDLE> = None;
        let mut tone: Option<Tone> = None;
        while !stop.load(Ordering::Relaxed) && out.connected() {
            if out.tone() != tone.is_some() {
                tone = out.tone().then(Tone::start);
            }
            if out.priority() != mmcss.is_some() {
                use windows::Win32::System::Threading::{
                    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
                };
                match mmcss.take() {
                    Some(h) => {
                        let _ = AvRevertMmThreadCharacteristics(h);
                    }
                    None => {
                        let mut task = 0u32;
                        mmcss = AvSetMmThreadCharacteristicsW(
                            windows::core::w!("Pro Audio"),
                            &mut task,
                        )
                        .ok();
                        if mmcss.is_some() {
                            c.prio.store(true, Ordering::Relaxed);
                        }
                    }
                }
            }
            // The viewer's choice (v21): played there with these speakers
            // silent, nowhere (still silent), or here.
            let m = out.mode();
            if m == SOUND_MODE_HOST {
                if muted.take().is_some() {
                    c.played_here.store(true, Ordering::Relaxed);
                }
            } else if mute && muted.is_none() {
                muted = mute_now(&dev, c);
            }
            let mut got = false;
            loop {
                let n = cap.GetNextPacketSize().map_err(e("read"))?;
                if n == 0 {
                    break;
                }
                let mut data = std::ptr::null_mut();
                let (mut frames, mut flags) = (0u32, 0u32);
                // The device's own time for the packet's first sample (100 ns,
                // the performance counter `clock::now_us` uses).
                let mut qpc = 0u64;
                cap.GetBuffer(
                    &mut data,
                    &mut frames,
                    &mut flags,
                    None,
                    Some(std::ptr::addr_of_mut!(qpc)),
                )
                .map_err(e("read"))?;
                if fifo.is_empty() {
                    // AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR (4): no good time.
                    fifo_ts = if qpc != 0 && flags & 4 == 0 {
                        qpc / 10
                    } else {
                        clock::now_us()
                    };
                }
                let len = frames as usize * 2;
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    fifo.resize(fifo.len() + len, 0.0);
                } else {
                    fifo.extend_from_slice(std::slice::from_raw_parts(data.cast::<f32>(), len));
                }
                cap.ReleaseBuffer(frames).map_err(e("read"))?;
                got = true;
            }
            let now = clock::now_us();
            if got {
                // A wait for Windows' next packet while sound plays (it
                // sends every 10 ms; a pause over a second is sound that
                // stopped, not a stall).
                let gap = now.saturating_sub(last_data);
                if gap > 30_000 && gap < 1_000_000 {
                    c.stalls.fetch_add(1, Ordering::Relaxed);
                    c.stall_max_us.fetch_max(gap, Ordering::Relaxed);
                }
                last_data = now;
            }
            // While sound flows: a frame whenever 10 ms are here, stamped
            // with when its first sample was captured (the device's time).
            let mut sent = 0;
            while fifo.len() >= FRAME_LEN {
                if m == SOUND_MODE_VIEWER {
                    out.send(&fifo[..FRAME_LEN], fifo_ts);
                    c.frames.fetch_add(1, Ordering::Relaxed);
                    let d = now.saturating_sub(fifo_ts + 10_000);
                    c.handover_sum_us.fetch_add(d, Ordering::Relaxed);
                    c.handover_n.fetch_add(1, Ordering::Relaxed);
                    c.handover_max_us.fetch_max(d, Ordering::Relaxed);
                } else {
                    c.off_frames.fetch_add(1, Ordering::Relaxed);
                }
                fifo.drain(..FRAME_LEN);
                fifo_ts += 10_000;
                sent += 1;
            }
            if sent > 0 {
                next_silence = now + 10_000;
            } else if now.saturating_sub(last_data) >= 20_000 && now >= next_silence {
                // Nothing playing: silence on a 10 ms clock (with what was
                // left of the last sound first).
                let mut frame = silence;
                let k = fifo.len().min(FRAME_LEN);
                frame[..k].copy_from_slice(&fifo[..k]);
                fifo.clear();
                if m == SOUND_MODE_VIEWER {
                    out.send(&frame, now);
                    c.frames.fetch_add(1, Ordering::Relaxed);
                    c.silent_frames.fetch_add(1, Ordering::Relaxed);
                } else {
                    c.off_frames.fetch_add(1, Ordering::Relaxed);
                }
                next_silence += 10_000;
                if now > next_silence + 50_000 {
                    next_silence = now + 10_000; // after a stall: no burst
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let _ = client.Stop();
        if let Some(h) = mmcss {
            let _ = windows::Win32::System::Threading::AvRevertMmThreadCharacteristics(h);
        }
    }
    Ok(())
}

/// The output's name in Windows' sound settings ("Speakers (Realtek(R)
/// Audio)"), for the results.
unsafe fn device_name(dev: &IMMDevice) -> String {
    use windows::Win32::Foundation::PROPERTYKEY;
    use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
    use windows::Win32::System::Com::{CoTaskMemFree, STGM_READ};
    // PKEY_Device_FriendlyName.
    const NAME: PROPERTYKEY = PROPERTYKEY {
        fmtid: windows::core::GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
        pid: 14,
    };
    let Ok(store) = dev.OpenPropertyStore(STGM_READ) else {
        return "?".into();
    };
    let Ok(v) = store.GetValue(&NAME) else {
        return "?".into();
    };
    match PropVariantToStringAlloc(&v) {
        Ok(p) => {
            let s = p.to_string().unwrap_or_default();
            CoTaskMemFree(Some(p.0 as *const _));
            s
        }
        Err(_) => "?".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Media::Audio::IAudioRenderClient;

    /// Mutes the default output for ~2 s, plays a quiet tone into it (so
    /// nothing is heard) and checks whether loopback still captures it:
    /// whether "speakers silent while viewed" works on this PC's device.
    /// Run by hand: `cargo test -p glass-win loopback_hears -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn loopback_hears_through_mute() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let en: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
            let dev = en.GetDefaultAudioEndpoint(eRender, eConsole).unwrap();
            let vol: IAudioEndpointVolume = dev.Activate(CLSCTX_ALL, None).unwrap();
            let was = vol.GetMute().unwrap();
            vol.SetMute(true, std::ptr::null()).unwrap();
            let _restore = Muted(vol, was);
            let fmt = WAVEFORMATEX {
                wFormatTag: 3,
                nChannels: 2,
                nSamplesPerSec: 48_000,
                nAvgBytesPerSec: 48_000 * 8,
                nBlockAlign: 8,
                wBitsPerSample: 32,
                cbSize: 0,
            };
            let flags =
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            let play: IAudioClient = dev.Activate(CLSCTX_ALL, None).unwrap();
            play.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 1_000_000, 0, &fmt, None)
                .unwrap();
            let render: IAudioRenderClient = play.GetService().unwrap();
            let size = play.GetBufferSize().unwrap();
            let rec: IAudioClient = dev.Activate(CLSCTX_ALL, None).unwrap();
            rec.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                flags | AUDCLNT_STREAMFLAGS_LOOPBACK,
                200_000,
                0,
                &fmt,
                None,
            )
            .unwrap();
            let cap: IAudioCaptureClient = rec.GetService().unwrap();
            play.Start().unwrap();
            rec.Start().unwrap();
            let (mut t, mut sum, mut n) = (0u64, 0f64, 0u64);
            let start = std::time::Instant::now();
            while start.elapsed().as_millis() < 1_500 {
                let pad = play.GetCurrentPadding().unwrap();
                let free = size - pad;
                if free > 0 {
                    let p = render.GetBuffer(free).unwrap().cast::<f32>();
                    for i in 0..free as usize {
                        let v =
                            ((t as f32) * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.05;
                        *p.add(i * 2) = v;
                        *p.add(i * 2 + 1) = v;
                        t += 1;
                    }
                    render.ReleaseBuffer(free, 0).unwrap();
                }
                while cap.GetNextPacketSize().unwrap() > 0 {
                    let mut data = std::ptr::null_mut();
                    let (mut frames, mut fl) = (0u32, 0u32);
                    cap.GetBuffer(&mut data, &mut frames, &mut fl, None, None)
                        .unwrap();
                    if fl & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 == 0 && !data.is_null() {
                        for v in std::slice::from_raw_parts(data.cast::<f32>(), frames as usize * 2)
                        {
                            sum += (*v as f64) * (*v as f64);
                            n += 1;
                        }
                    }
                    cap.ReleaseBuffer(frames).unwrap();
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let _ = play.Stop();
            let _ = rec.Stop();
            let rms = (sum / n.max(1) as f64).sqrt();
            // The tone's RMS is 0.05 / sqrt(2) = 0.035.
            println!("loopback while muted: {n} samples, RMS {rms:.4} (the tone is 0.0354)");
        }
    }

    /// How loud this PC's default output is for 5 s, as Glass's capture
    /// hears it (loopback): play something first. By hand:
    /// `cargo test -p glass-win loopback_level -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn loopback_level() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let en: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
            let dev = en.GetDefaultAudioEndpoint(eRender, eConsole).unwrap();
            let fmt = WAVEFORMATEX {
                wFormatTag: 3,
                nChannels: 2,
                nSamplesPerSec: 48_000,
                nAvgBytesPerSec: 48_000 * 8,
                nBlockAlign: 8,
                wBitsPerSample: 32,
                cbSize: 0,
            };
            let flags =
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            let rec: IAudioClient = dev.Activate(CLSCTX_ALL, None).unwrap();
            rec.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                flags | AUDCLNT_STREAMFLAGS_LOOPBACK,
                200_000,
                0,
                &fmt,
                None,
            )
            .unwrap();
            let cap: IAudioCaptureClient = rec.GetService().unwrap();
            rec.Start().unwrap();
            let (mut sum, mut n, mut peak, mut silent, mut packets) =
                (0f64, 0u64, 0f32, 0u32, 0u32);
            let start = std::time::Instant::now();
            while start.elapsed().as_millis() < 5_000 {
                while cap.GetNextPacketSize().unwrap() > 0 {
                    let mut data = std::ptr::null_mut();
                    let (mut frames, mut fl) = (0u32, 0u32);
                    cap.GetBuffer(&mut data, &mut frames, &mut fl, None, None)
                        .unwrap();
                    packets += 1;
                    if fl & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                        silent += 1;
                    } else {
                        for v in std::slice::from_raw_parts(data.cast::<f32>(), frames as usize * 2)
                        {
                            sum += (*v as f64) * (*v as f64);
                            n += 1;
                            peak = peak.max(v.abs());
                        }
                    }
                    cap.ReleaseBuffer(frames).unwrap();
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let _ = rec.Stop();
            let rms = (sum / n.max(1) as f64).sqrt();
            println!(
                "loopback of \"{}\": {packets} packets ({silent} flagged silent), RMS {rms:.4}, peak {peak:.4}",
                device_name(&dev)
            );
        }
    }
}
