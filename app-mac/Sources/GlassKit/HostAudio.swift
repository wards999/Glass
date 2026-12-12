import CGlassCore
import CoreAudio
import CoreMedia
import Foundation
import ScreenCaptureKit

/// The Mac host's sound (M4b step 3): everything the Mac plays, captured
/// with ScreenCaptureKit (Glass's own sound left out), cut into 10 ms
/// frames and sent through core (Opus, the same path as a PC host's). Its
/// own stream, so it carries on across view changes. While it runs, the
/// Mac's output is muted so the sound plays only on the viewer;
/// ScreenCaptureKit takes it from the apps, before the speakers.
public final class HostAudio: NSObject, SCStreamOutput, SCStreamDelegate {
    private let out: OpaquePointer
    private let queue = DispatchQueue(label: "glass.host-audio", qos: .userInteractive)
    private var stream: SCStream?
    /// Interleaved stereo waiting to fill a frame (only on `queue`).
    private var pending: [Float] = []
    private var frame = [Float](repeating: 0, count: Int(GLASS_AUDIO_FRAME_LEN))
    private let lock = NSLock()
    private var _frames: UInt64 = 0
    private var _silent: UInt64 = 0
    private var _problem: String?
    /// Frames not sent: the viewer had its sound off (v21).
    private var _off: UInt64 = 0
    /// Played on this Mac's speakers for a while (the viewer's choice).
    private var _playedHere = false
    /// From a frame's last sample (ScreenCaptureKit's time) to handing it
    /// on (µs): sum, count, worst. ScreenCaptureKit's own delay, for A/V.
    private var _handSum: UInt64 = 0
    private var _handN: UInt64 = 0
    private var _handMax: UInt64 = 0
    private var stopped = false
    private var mute: OutputMute?
    /// The Core Audio tap, once in use (an `AudioTap`; only on `queue`).
    private var tap: AnyObject?
    /// The tap's device rate to 48 kHz (only on `queue`): where the next
    /// output sample sits in the input (-1 = the previous block's last), the
    /// previous block's last sample, and a scratch block.
    private var rsPos = 0.0
    private var rsPrev: (Float, Float) = (0, 0)
    private var scratch: [Float] = []
    /// Silence while the tap sends nothing (nothing playing), on a 10 ms
    /// clock as on a PC host (only on `queue`).
    private var silence: DispatchSourceTimer?
    private var lastTapUs: UInt64 = 0
    private var nextSilenceUs: UInt64 = 0
    private var _method = "ScreenCaptureKit" // until the tap takes over

    /// `out` from `GlassHostSession.audioOut()`; freed here.
    public init(out: OpaquePointer) {
        self.out = out
        pending.reserveCapacity(Int(GLASS_AUDIO_FRAME_LEN) * 4)
    }

    deinit { glass_audio_out_free(out) }

    public var frames: UInt64 { lock.withLock { _frames } }
    public var silent: UInt64 { lock.withLock { _silent } }
    public var problem: String? { lock.withLock { _problem } }
    /// The Mac's output was muted for the session.
    public var muted: Bool { lock.withLock { mute?.mutedOnce ?? false } }
    public var offFrames: UInt64 { lock.withLock { _off } }
    /// How the sound was captured (for the results).
    public var method: String { lock.withLock { _method } }
    public var playedHere: Bool { lock.withLock { _playedHere } }
    /// For the results: how long ScreenCaptureKit held each frame.
    public var handoverLine: String {
        lock.withLock {
            String(format: "handed on %.1f ms after a frame's last sample (worst %.1f)",
                   Double(_handSum) / Double(max(_handN, 1)) / 1e3, Double(_handMax) / 1e3)
        }
    }

    /// `tap`: the Core Audio tap first (the default since m5-test78),
    /// ScreenCaptureKit if it can't start; otherwise ScreenCaptureKit (a
    /// scorecard session, which picks after its trial value comes).
    public func start(display: CGDirectDisplayID, tap preferTap: Bool = false) {
        lock.withLock { mute = OutputMute() }
        guard preferTap else { return startSCK(display: display) }
        queue.async { [self] in
            if !startTap() { startSCK(display: display) }
        }
    }

    private func startSCK(display: CGDirectDisplayID) {
        SCShareableContent.getExcludingDesktopWindows(false, onScreenWindowsOnly: true) { [self] content, error in
            guard let content, let d = content.displays.first(where: { $0.displayID == display }) ?? content.displays.first else {
                note("no display for sound capture: \(error?.localizedDescription ?? "none")")
                return
            }
            let cfg = SCStreamConfiguration()
            cfg.capturesAudio = true
            cfg.excludesCurrentProcessAudio = true
            cfg.sampleRate = 48_000
            cfg.channelCount = 2
            // Sound only: the smallest picture, as rarely as it allows.
            cfg.width = 2
            cfg.height = 2
            cfg.minimumFrameInterval = CMTime(value: 1, timescale: 1)
            cfg.showsCursor = false
            let s = SCStream(filter: SCContentFilter(display: d, excludingWindows: []), configuration: cfg, delegate: self)
            do {
                try s.addStreamOutput(self, type: .audio, sampleHandlerQueue: queue)
            } catch {
                note("sound capture: \(error.localizedDescription)")
                return
            }
            stream = s
            s.startCapture { [self] error in
                if let error { note("sound capture: \(error.localizedDescription)") }
            }
        }
    }

    /// Trial `soundtap`: captures with a Core Audio tap instead (macOS
    /// 14.2+), handed over in small pieces as it plays. ScreenCaptureKit
    /// carries on if the tap can't start; the results say why.
    public func useTap() {
        queue.async { [self] in
            guard tap == nil, !lock.withLock({ stopped }) else { return }
            startTap()
        }
    }

    /// Starts the tap (on `queue`); false (and why, in `method`) if it can't.
    @discardableResult
    private func startTap() -> Bool {
            guard #available(macOS 14.2, *) else {
                lock.withLock { _method = "ScreenCaptureKit (the audio tap needs macOS 14.2)" }
                return false
            }
            do {
                let t = try AudioTap(queue: queue) { [weak self] bufs, asbd, us in
                    self?.tapped(bufs, asbd, us)
                }
                tap = t
                stream?.stopCapture { _ in }
                stream = nil
                pending.removeAll(keepingCapacity: true)
                lastTapUs = GlassClock.nowUs()
                let timer = DispatchSource.makeTimerSource(queue: queue)
                timer.schedule(deadline: .now() + .milliseconds(10), repeating: .milliseconds(10),
                               leeway: .milliseconds(1))
                timer.setEventHandler { [weak self] in self?.fillSilence() }
                timer.resume()
                silence = timer
                let rate = Int(t.rate)
                lock.withLock {
                    _method = rate == 48_000 ? "a Core Audio tap"
                        : "a Core Audio tap (its device at \(rate) Hz, converted to 48 kHz)"
                }
                return true
            } catch {
                lock.withLock { _method = "ScreenCaptureKit (the audio tap failed: \(error))" }
                return false
            }
    }

    public func stop() {
        stream?.stopCapture { _ in }
        stream = nil
        // Not on `queue`: stopping waits for the tap's last block there.
        let t: AnyObject? = queue.sync {
            let t = tap
            tap = nil
            silence?.cancel()
            silence = nil
            return t
        }
        if #available(macOS 14.2, *) { (t as? AudioTap)?.stop() }
        lock.withLock {
            stopped = true
            mute?.restore()
        }
    }

    /// The viewer's choice (v21): its sound played there with this Mac's
    /// speakers silent, nowhere (still silent), or here.
    private func follow(_ mode: UInt8) {
        lock.withLock {
            guard !stopped, let m = mute else { return }
            if mode == UInt8(GLASS_SOUND_MODE_HOST) {
                if m.active {
                    m.restore()
                    _playedHere = true
                }
            } else if !m.active, m.mutedOnce {
                mute = OutputMute() // silent again
            }
        }
    }

    public func stream(_ stream: SCStream, didStopWithError error: Error) {
        note("sound capture stopped: \(error.localizedDescription)")
    }

    private func note(_ s: String) { lock.withLock { if _problem == nil { _problem = s } } }

    public func stream(_ stream: SCStream, didOutputSampleBuffer sb: CMSampleBuffer, of type: SCStreamOutputType) {
        guard tap == nil, type == .audio, sb.isValid,
              let fmt = CMSampleBufferGetFormatDescription(sb),
              let asbd = CMAudioFormatDescriptionGetStreamBasicDescription(fmt)?.pointee,
              asbd.mFormatID == kAudioFormatLinearPCM, asbd.mFormatFlags & kAudioFormatFlagIsFloat != 0,
              asbd.mBitsPerChannel == 32 else { return }
        if asbd.mSampleRate != 48_000 {
            note("sound at \(Int(asbd.mSampleRate)) Hz, not 48 kHz: not sent")
            return
        }
        let n = CMSampleBufferGetNumSamples(sb)
        guard n > 0 else { return }
        var block: CMBlockBuffer?
        var size = 0
        CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(sb, bufferListSizeNeededOut: &size, bufferListOut: nil,
                                                                bufferListSize: 0, blockBufferAllocator: nil,
                                                                blockBufferMemoryAllocator: nil, flags: 0, blockBufferOut: nil)
        let raw = UnsafeMutableRawPointer.allocate(byteCount: size, alignment: 16)
        defer { raw.deallocate() }
        let abl = raw.bindMemory(to: AudioBufferList.self, capacity: 1)
        guard CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
            sb, bufferListSizeNeededOut: nil, bufferListOut: abl, bufferListSize: size,
            blockBufferAllocator: nil, blockBufferMemoryAllocator: nil,
            flags: kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment, blockBufferOut: &block) == noErr else { return }
        let bufs = UnsafeMutableAudioBufferListPointer(abl)
        let interleaved = asbd.mFormatFlags & kAudioFormatFlagIsNonInterleaved == 0
        guard Self.append(bufs, frames: n, channels: Int(asbd.mChannelsPerFrame), interleaved: interleaved,
                          into: &pending) else { return }
        // When the newest sample waiting was captured.
        let pts = CMSampleBufferGetPresentationTimeStamp(sb)
        let endUs = (pts.isValid ? UInt64(max(0, pts.seconds * 1e6)) : GlassClock.nowUs()) + UInt64(n) * 1_000_000 / 48_000
        sendPending(endUs: endUs)
    }

    /// The tap's sound (on `queue`): `startUs` is when its first sample was
    /// captured.
    private func tapped(_ bufs: UnsafeMutableAudioBufferListPointer, _ asbd: AudioStreamBasicDescription, _ startUs: UInt64) {
        guard tap != nil else { return } // stopped meanwhile
        let interleaved = asbd.mFormatFlags & kAudioFormatFlagIsNonInterleaved == 0
        let ch = max(Int(asbd.mChannelsPerFrame), 1)
        let bytes = Int(bufs.first?.mDataByteSize ?? 0)
        let n = interleaved ? bytes / (4 * ch) : bytes / 4
        guard n > 0 else { return }
        lastTapUs = GlassClock.nowUs()
        // The tap comes at its device's rate (m5-test74: 44.1 kHz on the
        // MacBook, taken as 48: 9 % short, 366 gaps in 43 s).
        let rate = asbd.mSampleRate > 0 ? asbd.mSampleRate : 48_000
        if rate == 48_000 {
            guard Self.append(bufs, frames: n, channels: ch, interleaved: interleaved, into: &pending) else { return }
        } else {
            scratch.removeAll(keepingCapacity: true)
            guard Self.append(bufs, frames: n, channels: ch, interleaved: interleaved, into: &scratch) else { return }
            resample(frames: n, ratio: rate / 48_000)
        }
        sendPending(endUs: startUs + UInt64(Double(n) * 1e6 / rate))
    }

    /// `scratch` (`n` stereo samples at the tap's rate) into `pending` at
    /// 48 kHz: linear between neighbours, carried across blocks.
    private func resample(frames n: Int, ratio: Double) {
        while rsPos < Double(n - 1) {
            let i = Int(rsPos.rounded(.down))
            let t = Float(rsPos - Double(i))
            let (al, ar) = i < 0 ? rsPrev : (scratch[i * 2], scratch[i * 2 + 1])
            let (bl, br) = (scratch[(i + 1) * 2], scratch[(i + 1) * 2 + 1])
            pending.append(al + (bl - al) * t)
            pending.append(ar + (br - ar) * t)
            rsPos += ratio
        }
        rsPos -= Double(n)
        rsPrev = (scratch[(n - 1) * 2], scratch[(n - 1) * 2 + 1])
    }

    /// Every 10 ms while the tap runs: nothing from it for 20 ms (nothing
    /// playing) sends silence on a 10 ms clock, with what was left first,
    /// so the viewer's sound never stops (m5-test74: it did).
    private func fillSilence() {
        guard tap != nil else { return }
        let now = GlassClock.nowUs()
        if now &- lastTapUs < 20_000 {
            nextSilenceUs = now
            return
        }
        guard now >= nextSilenceUs else { return }
        let len = Int(GLASS_AUDIO_FRAME_LEN)
        let short = (len - pending.count % len) % len
        pending.append(contentsOf: repeatElement(Float(0), count: short == 0 && pending.isEmpty ? len : short))
        sendPending(endUs: now)
        nextSilenceUs &+= 10_000
        if now > nextSilenceUs &+ 50_000 { nextSilenceUs = now &+ 10_000 } // after a stall: no burst
    }

    /// Adds `n` samples to `pending` as interleaved stereo (mono doubled,
    /// extra channels dropped). False if the buffers aren't readable.
    private static func append(_ bufs: UnsafeMutableAudioBufferListPointer, frames n: Int, channels ch: Int,
                               interleaved: Bool, into out: inout [Float]) -> Bool {
        guard let p = bufs.first?.mData?.assumingMemoryBound(to: Float.self) else { return false }
        let right = !interleaved && bufs.count > 1 ? bufs[1].mData?.assumingMemoryBound(to: Float.self) : nil
        for i in 0..<n {
            let l: Float, r: Float
            if interleaved {
                l = p[i * ch]
                r = ch > 1 ? p[i * ch + 1] : l
            } else {
                l = p[i]
                r = right?[i] ?? l
            }
            out.append(l)
            out.append(r)
        }
        return true
    }

    /// Sends what's waiting as 10 ms frames; `endUs` is when the newest
    /// sample waiting was captured.
    private func sendPending(endUs: UInt64) {
        let len = Int(GLASS_AUDIO_FRAME_LEN)
        let mode = glass_audio_out_mode(out)
        follow(mode)
        let now = GlassClock.nowUs()
        var used = 0
        while pending.count - used >= len {
            let waitingAfter = (pending.count - used - len) / 2
            let ts = endUs &- UInt64(waitingAfter + len / 2) * 1_000_000 / 48_000
            var loud = false
            for k in 0..<len {
                let v = pending[used + k]
                frame[k] = v
                if v > 1e-4 || v < -1e-4 { loud = true }
            }
            used += len
            let sent = frame.withUnsafeBufferPointer { glass_audio_out_send(out, $0.baseAddress, len, ts) }
            if sent {
                let end = ts &+ 10_000
                let d = now > end ? now - end : 0
                lock.withLock {
                    _frames += 1
                    if !loud { _silent += 1 }
                    _handSum += d
                    _handN += 1
                    _handMax = max(_handMax, d)
                }
            } else if mode != UInt8(GLASS_SOUND_MODE_VIEWER) {
                lock.withLock { _off += 1 }
            }
        }
        if used > 0 { pending.removeFirst(used) }
    }
}

/// The Mac's sound through a Core Audio tap (trial `soundtap`, macOS 14.2+):
/// every process's output but Glass's, from a private aggregate device on
/// the default output, delivered on `queue` each I/O cycle (a few ms)
/// rather than ScreenCaptureKit's larger, later pieces. 48 kHz float only
/// (Glass's sound path); otherwise it doesn't start and ScreenCaptureKit
/// carries on.
@available(macOS 14.2, *)
final class AudioTap {
    struct Failure: Error, CustomStringConvertible {
        let description: String
    }

    private var tapID = AudioObjectID(kAudioObjectUnknown)
    private var aggID = AudioObjectID(kAudioObjectUnknown)
    private var procID: AudioDeviceIOProcID?
    /// The rate its I/O runs at (its device's, not always 48 kHz).
    private(set) var rate: Double = 48_000

    /// `onAudio(buffers, format, first sample's capture time in µs)`.
    init(queue: DispatchQueue,
         onAudio: @escaping (UnsafeMutableAudioBufferListPointer, AudioStreamBasicDescription, UInt64) -> Void) throws {
        let desc = CATapDescription(stereoGlobalTapButExcludeProcesses: Self.ownProcess())
        desc.uuid = UUID()
        desc.isPrivate = true
        desc.muteBehavior = .unmuted
        var err = AudioHardwareCreateProcessTap(desc, &tapID)
        guard err == noErr else { throw Failure(description: "no tap (\(err); System Audio Recording allowed?)") }
        var fmt = AudioStreamBasicDescription()
        var size = UInt32(MemoryLayout<AudioStreamBasicDescription>.size)
        var addr = AudioObjectPropertyAddress(mSelector: kAudioTapPropertyFormat, mScope: kAudioObjectPropertyScopeGlobal,
                                              mElement: kAudioObjectPropertyElementMain)
        err = AudioObjectGetPropertyData(tapID, &addr, 0, nil, &size, &fmt)
        guard err == noErr else { destroy(); throw Failure(description: "no format (\(err))") }
        guard fmt.mFormatID == kAudioFormatLinearPCM, fmt.mFormatFlags & kAudioFormatFlagIsFloat != 0,
              fmt.mBitsPerChannel == 32 else { destroy(); throw Failure(description: "not float sound") }
        let output: String
        do { output = try Self.defaultOutputUID() } catch { destroy(); throw error }
        let agg: [String: Any] = [
            kAudioAggregateDeviceNameKey: "Glass sound",
            kAudioAggregateDeviceUIDKey: UUID().uuidString,
            kAudioAggregateDeviceMainSubDeviceKey: output,
            kAudioAggregateDeviceIsPrivateKey: true,
            kAudioAggregateDeviceIsStackedKey: false,
            kAudioAggregateDeviceTapAutoStartKey: true,
            kAudioAggregateDeviceSubDeviceListKey: [[kAudioSubDeviceUIDKey: output]],
            kAudioAggregateDeviceTapListKey: [[kAudioSubTapDriftCompensationKey: true,
                                               kAudioSubTapUIDKey: desc.uuid.uuidString]],
        ]
        err = AudioHardwareCreateAggregateDevice(agg as CFDictionary, &aggID)
        guard err == noErr else { destroy(); throw Failure(description: "no aggregate device (\(err))") }
        // The tap is resampled to the device's own rate, which its I/O runs
        // at (m5-test74: 44.1 kHz, while the tap said 48).
        var nominal: Float64 = 0
        var nsize = UInt32(MemoryLayout<Float64>.size)
        var naddr = AudioObjectPropertyAddress(mSelector: kAudioDevicePropertyNominalSampleRate,
                                               mScope: kAudioObjectPropertyScopeGlobal,
                                               mElement: kAudioObjectPropertyElementMain)
        if AudioObjectGetPropertyData(aggID, &naddr, 0, nil, &nsize, &nominal) == noErr, nominal > 0 {
            fmt.mSampleRate = nominal
        }
        rate = fmt.mSampleRate
        let format = fmt
        err = AudioDeviceCreateIOProcIDWithBlock(&procID, aggID, queue) { _, input, inputTime, _, _ in
            let t = inputTime.pointee
            let us = t.mFlags.contains(.hostTimeValid) ? AudioConvertHostTimeToNanos(t.mHostTime) / 1_000 : GlassClock.nowUs()
            onAudio(UnsafeMutableAudioBufferListPointer(UnsafeMutablePointer(mutating: input)), format, us)
        }
        guard err == noErr, let p = procID else { destroy(); throw Failure(description: "no I/O (\(err))") }
        err = AudioDeviceStart(aggID, p)
        guard err == noErr else { destroy(); throw Failure(description: "didn't start (\(err))") }
    }

    deinit { stop() }

    func stop() {
        if let p = procID {
            AudioDeviceStop(aggID, p)
            AudioDeviceDestroyIOProcID(aggID, p)
            procID = nil
        }
        destroy()
    }

    private func destroy() {
        if let p = procID {
            AudioDeviceDestroyIOProcID(aggID, p)
            procID = nil
        }
        if aggID != kAudioObjectUnknown {
            AudioHardwareDestroyAggregateDevice(aggID)
            aggID = AudioObjectID(kAudioObjectUnknown)
        }
        if tapID != kAudioObjectUnknown {
            AudioHardwareDestroyProcessTap(tapID)
            tapID = AudioObjectID(kAudioObjectUnknown)
        }
    }

    /// Glass itself (its own sound, if any, is left out).
    private static func ownProcess() -> [AudioObjectID] {
        var pid = getpid()
        var obj = AudioObjectID(kAudioObjectUnknown)
        var addr = AudioObjectPropertyAddress(mSelector: kAudioHardwarePropertyTranslatePIDToProcessObject,
                                              mScope: kAudioObjectPropertyScopeGlobal,
                                              mElement: kAudioObjectPropertyElementMain)
        var size = UInt32(MemoryLayout<AudioObjectID>.size)
        let err = AudioObjectGetPropertyData(AudioObjectID(kAudioObjectSystemObject), &addr,
                                             UInt32(MemoryLayout<pid_t>.size), &pid, &size, &obj)
        return err == noErr && obj != kAudioObjectUnknown ? [obj] : []
    }

    private static func defaultOutputUID() throws -> String {
        var dev = AudioObjectID(kAudioObjectUnknown)
        var addr = AudioObjectPropertyAddress(mSelector: kAudioHardwarePropertyDefaultOutputDevice,
                                              mScope: kAudioObjectPropertyScopeGlobal,
                                              mElement: kAudioObjectPropertyElementMain)
        var size = UInt32(MemoryLayout<AudioObjectID>.size)
        var err = AudioObjectGetPropertyData(AudioObjectID(kAudioObjectSystemObject), &addr, 0, nil, &size, &dev)
        guard err == noErr else { throw Failure(description: "no output device (\(err))") }
        var uid: Unmanaged<CFString>?
        addr.mSelector = kAudioDevicePropertyDeviceUID
        size = UInt32(MemoryLayout<Unmanaged<CFString>?>.size)
        err = AudioObjectGetPropertyData(dev, &addr, 0, nil, &size, &uid)
        guard err == noErr, let u = uid?.takeRetainedValue() else { throw Failure(description: "no output id (\(err))") }
        return u as String
    }
}

/// Mutes the Mac's default output while the Mac is viewed (M4b: the sound
/// plays only on the viewer), and puts it back as it was.
/// This Mac's speakers muted while it's viewed. Shared by every host
/// session (m5-test167): the first mutes and remembers whether they were
/// on, the last puts that back. Until 166 each session kept its own "was":
/// one that started before the last one's restore saw "muted" and put that
/// back, leaving the Mac silent (12 Dec, after back-to-back test sessions:
/// no sound when this Mac viewed the PC either). A marker in the defaults
/// lets `recover()` unmute after a crash.
public final class OutputMute {
    private static let lock = NSLock()
    private static var holders = 0
    private static var device = AudioObjectID(kAudioObjectUnknown)
    /// Glass muted them (they were on before the first session).
    private static var ours = false
    private static let marker = "glassMutedOutputDevice"
    private static var muteAddr = AudioObjectPropertyAddress(mSelector: kAudioDevicePropertyMute,
                                                             mScope: kAudioDevicePropertyScopeOutput,
                                                             mElement: kAudioObjectPropertyElementMain)
    private var done = false
    private(set) var mutedOnce = false
    /// Muted now (not yet restored).
    var active: Bool { done }

    init() {
        Self.lock.withLock {
            if Self.holders == 0 {
                Self.ours = false
                var addr = AudioObjectPropertyAddress(mSelector: kAudioHardwarePropertyDefaultOutputDevice,
                                                      mScope: kAudioObjectPropertyScopeGlobal,
                                                      mElement: kAudioObjectPropertyElementMain)
                var size = UInt32(MemoryLayout<AudioObjectID>.size)
                var dev = AudioObjectID(kAudioObjectUnknown)
                guard AudioObjectGetPropertyData(AudioObjectID(kAudioObjectSystemObject), &addr, 0, nil, &size, &dev) == noErr,
                      AudioObjectHasProperty(dev, &Self.muteAddr) else { return }
                Self.device = dev
                var was: UInt32 = 0
                size = UInt32(MemoryLayout<UInt32>.size)
                guard AudioObjectGetPropertyData(dev, &Self.muteAddr, 0, nil, &size, &was) == noErr else { return }
                if was == 0 {
                    var on: UInt32 = 1
                    guard AudioObjectSetPropertyData(dev, &Self.muteAddr, 0, nil, size, &on) == noErr else { return }
                    Self.ours = true
                    UserDefaults.standard.set(Int(dev), forKey: Self.marker)
                }
            }
            Self.holders += 1
            done = true
            mutedOnce = true
        }
    }

    func restore() {
        Self.lock.withLock {
            guard done else { return }
            done = false
            Self.holders -= 1
            if Self.holders == 0 { Self.unmuteIfOurs() }
        }
    }

    /// Under `lock`, no holders left.
    private static func unmuteIfOurs() {
        if ours {
            var off: UInt32 = 0
            _ = AudioObjectSetPropertyData(device, &muteAddr, 0, nil, UInt32(MemoryLayout<UInt32>.size), &off)
            ours = false
        }
        UserDefaults.standard.removeObject(forKey: marker)
    }

    /// At launch: speakers Glass muted and never put back (it quit or
    /// crashed while viewed) are turned on again.
    public static func recover() {
        lock.withLock {
            guard holders == 0, let id = UserDefaults.standard.object(forKey: marker) as? Int else { return }
            device = AudioObjectID(id)
            ours = true
            unmuteIfOurs()
        }
    }
}
