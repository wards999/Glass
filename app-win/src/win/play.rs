//! The host's sound on the Windows viewer (M4b step 3): core decodes it
//! into a `PcmRing` (48 kHz stereo float, its playout buffer and catch-up
//! logic shared with the Mac viewer); this plays the ring through WASAPI,
//! shared mode, event-driven with a 10 ms period, Windows converting to the
//! device's own format.
//!
//! The render thread only reads the ring (lock-free) and copies into the
//! device's buffer: no allocation, no lock, no logging.

use glass_core::audio::PcmRing;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioClient, IAudioClient3, IAudioRenderClient, IMMDeviceEnumerator,
    MMDeviceEnumerator, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

/// Plays until dropped.
pub struct Player {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// The device's own delay (ms: its latency plus our buffer), for A/V.
    pub output_ms: Arc<AtomicU32>,
    pub error: Arc<std::sync::Mutex<Option<String>>>,
    pub playing: Arc<AtomicBool>,
    /// The low-latency engine period in use (µs; 0: the usual one).
    pub period_us: Arc<AtomicU32>,
    /// Why low-latency mode wasn't used, when it was asked for.
    pub low_note: Arc<std::sync::Mutex<Option<String>>>,
}

impl Player {
    /// Plays `ring` (from `Client::audio_ring`, once the sound arrived) at
    /// `gain` (an `f32`'s bits: the bar's volume, 0 while off). `low`:
    /// Windows' low-latency shared mode if the device has it (trial
    /// `soundlow`).
    pub fn start(ring: Arc<PcmRing>, gain: Arc<AtomicU32>, low: bool) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let period_us = Arc::new(AtomicU32::new(0));
        let pu = period_us.clone();
        let low_note = Arc::new(std::sync::Mutex::new(None));
        let ln = low_note.clone();
        let output_ms = Arc::new(AtomicU32::new(0));
        let error = Arc::new(std::sync::Mutex::new(None));
        let playing = Arc::new(AtomicBool::new(false));
        let (s, o, er, pl) = (
            stop.clone(),
            output_ms.clone(),
            error.clone(),
            playing.clone(),
        );
        let thread = std::thread::Builder::new()
            .name("glass-play".into())
            .spawn(move || {
                // SAFETY: COM for this thread only.
                let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
                if let Err(e) = run(&ring, &s, &o, &pl, &gain, low, &pu, &ln) {
                    *er.lock().unwrap_or_else(|e| e.into_inner()) = Some(e);
                }
                pl.store(false, Ordering::Relaxed);
                unsafe { CoUninitialize() };
            })
            .ok();
        Self {
            stop,
            thread,
            output_ms,
            error,
            playing,
            period_us,
            low_note,
        }
    }

    /// For the results: empty while it plays fine.
    pub fn problem(&self) -> Option<String> {
        self.error.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn e(what: &'static str) -> impl Fn(windows::core::Error) -> String {
    move |err| format!("{what}: {err}")
}

#[allow(clippy::too_many_arguments)]
fn run(
    ring: &PcmRing,
    stop: &AtomicBool,
    output_ms: &AtomicU32,
    playing: &AtomicBool,
    gain: &AtomicU32,
    low: bool,
    period_us: &AtomicU32,
    low_note: &std::sync::Mutex<Option<String>>,
) -> Result<(), String> {
    // SAFETY: plain WASAPI calls on this thread's COM objects; the device
    // buffer is written only between GetBuffer and ReleaseBuffer, for the
    // frames it gave.
    unsafe {
        let en: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(e("devices"))?;
        let dev = en
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .map_err(e("no output device"))?;
        let mut client: IAudioClient = dev.Activate(CLSCTX_ALL, None).map_err(e("audio client"))?;
        let fmt = WAVEFORMATEX {
            wFormatTag: 3, // WAVE_FORMAT_IEEE_FLOAT
            nChannels: 2,
            nSamplesPerSec: 48_000,
            nAvgBytesPerSec: 48_000 * 8,
            nBlockAlign: 8,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        // Trial `soundlow`: the engine's smallest period (often 3 ms) when
        // the device has a shorter one than its usual 10 ms and takes this
        // format as it is (no conversion in this mode). Otherwise as usual.
        let mut low_ok = false;
        if low {
            let note = |n: String| *low_note.lock().unwrap_or_else(|e| e.into_inner()) = Some(n);
            let ms = |f: u32| f as f64 * 1e3 / 48_000.0;
            match dev.Activate::<IAudioClient3>(CLSCTX_ALL, None) {
                Err(err) => note(format!("not on this Windows ({err})")),
                Ok(c3) => {
                    let (mut def, mut fund, mut min, mut max) = (0u32, 0u32, 0u32, 0u32);
                    match c3
                        .GetSharedModeEnginePeriod(&fmt, &mut def, &mut fund, &mut min, &mut max)
                    {
                        Err(err) => note(format!("this format isn't the device's own ({err})")),
                        Ok(()) if min == 0 || min >= def => note(format!(
                            "this output has no shorter period (usual {:.1} ms, smallest {:.1} ms)",
                            ms(def),
                            ms(min)
                        )),
                        Ok(()) => match c3.InitializeSharedAudioStream(
                            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                            min,
                            &fmt,
                            None,
                        ) {
                            Err(err) => note(format!("{:.1} ms refused ({err})", ms(min))),
                            Ok(()) => {
                                if let Ok(c) = windows::core::Interface::cast::<IAudioClient>(&c3) {
                                    client = c;
                                    period_us.store(min * 1_000_000 / 48_000, Ordering::Relaxed);
                                    low_ok = true;
                                }
                            }
                        },
                    }
                }
            }
        }
        if !low_ok {
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                    100_000, // 10 ms
                    0,
                    &fmt,
                    None,
                )
                .map_err(e("playback"))?;
        }
        let event = CreateEventW(None, false, false, None).map_err(e("event"))?;
        let result = (|| {
            client.SetEventHandle(event).map_err(e("event"))?;
            let render: IAudioRenderClient = client.GetService().map_err(e("render"))?;
            let size = client.GetBufferSize().map_err(e("buffer"))?;
            let latency = client.GetStreamLatency().map_err(e("latency"))?;
            // Hundreds of ns: the device's latency plus our buffer.
            let ms = (latency as u64 + size as u64 * 10_000_000 / 48_000) / 10_000;
            output_ms.store(ms as u32, Ordering::Relaxed);
            // Start with the buffer full of silence.
            let p = render.GetBuffer(size).map_err(e("write"))?;
            std::ptr::write_bytes(p, 0, size as usize * 8);
            render.ReleaseBuffer(size, 0).map_err(e("write"))?;
            client.Start().map_err(e("start"))?;
            playing.store(true, Ordering::Relaxed);
            while !stop.load(Ordering::Relaxed) {
                if WaitForSingleObject(event, 100) != WAIT_OBJECT_0 {
                    continue;
                }
                let padding = client.GetCurrentPadding().map_err(e("write"))?;
                let free = size.saturating_sub(padding);
                if free == 0 {
                    continue;
                }
                let p = render.GetBuffer(free).map_err(e("write"))?;
                let out = std::slice::from_raw_parts_mut(p.cast::<f32>(), free as usize * 2);
                let n = ring.read(out, f32::from_bits(gain.load(Ordering::Relaxed)));
                // What didn't come plays as silence (the ring counts it).
                out[n..].fill(0.0);
                render.ReleaseBuffer(free, 0).map_err(e("write"))?;
            }
            let _ = client.Stop();
            Ok(())
        })();
        let _ = CloseHandle(event);
        result
    }
}
