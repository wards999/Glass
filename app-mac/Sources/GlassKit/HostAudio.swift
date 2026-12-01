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

    public func start(display: CGDirectDisplayID) {
        lock.withLock { mute = OutputMute() }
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
            guard #available(macOS 14.2, *) else {
                lock.withLock { _method = "ScreenCaptureKit (the audio tap needs macOS 14.2)" }
                return
            }
            do {
                let t = try AudioTap(queue: queue) { [weak self] bufs, asbd, us in
                    self?.tapped(bufs, asbd, us)
                }
                tap = t
                stream?.stopCapture { _ in }
                stream = nil
                pending.removeAll(keepingCapacity: true)
                lock.withLock { _method = "a Core Audio tap" }
            } catch {
                lock.withLock { _method = "ScreenCaptureKit (the audio tap failed: \(error))" }
            }
        }
    }

    public func stop() {
        stream?.stopCapture { _ in }
        stream = nil
        // Not on `queue`: stopping waits for the tap's last block there.
        let t: AnyObject? = queue.sync {
            let t = tap
            tap = nil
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
        guard append(bufs, frames: n, channels: Int(asbd.mChannelsPerFrame), interleaved: interleaved) else { return }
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
        guard n > 0, append(bufs, frames: n, channels: ch, interleaved: interleaved) else { return }
        sendPending(endUs: startUs + UInt64(n) * 1_000_000 / 48_000)
    }

    /// Adds `n` samples to `pending` as interleaved stereo (mono doubled,
    /// extra channels dropped). False if the buffers aren't readable.
    private func append(_ bufs: UnsafeMutableAudioBufferListPointer, frames n: Int, channels ch: Int, interleaved: Bool) -> Bool {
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
            pending.append(l)
            pending.append(r)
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
        guard fmt.mSampleRate == 48_000 else {
            destroy()
            throw Failure(description: "the output runs at \(Int(fmt.mSampleRate)) Hz, not 48 kHz")
        }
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
final class OutputMute {
    private var device = AudioObjectID(kAudioObjectUnknown)
    private var was: UInt32 = 0
    private var done = false
    private(set) var mutedOnce = false
    /// Muted now (not yet restored).
    var active: Bool { done }

    init() {
        var addr = AudioObjectPropertyAddress(mSelector: kAudioHardwarePropertyDefaultOutputDevice,
                                              mScope: kAudioObjectPropertyScopeGlobal,
                                              mElement: kAudioObjectPropertyElementMain)
        var size = UInt32(MemoryLayout<AudioObjectID>.size)
        guard AudioObjectGetPropertyData(AudioObjectID(kAudioObjectSystemObject), &addr, 0, nil, &size, &device) == noErr else { return }
        var mute = AudioObjectPropertyAddress(mSelector: kAudioDevicePropertyMute,
                                              mScope: kAudioDevicePropertyScopeOutput,
                                              mElement: kAudioObjectPropertyElementMain)
        guard AudioObjectHasProperty(device, &mute) else { return }
        size = UInt32(MemoryLayout<UInt32>.size)
        guard AudioObjectGetPropertyData(device, &mute, 0, nil, &size, &was) == noErr else { return }
        var on: UInt32 = 1
        done = AudioObjectSetPropertyData(device, &mute, 0, nil, size, &on) == noErr
        mutedOnce = done
    }

    func restore() {
        guard done else { return }
        var mute = AudioObjectPropertyAddress(mSelector: kAudioDevicePropertyMute,
                                              mScope: kAudioDevicePropertyScopeOutput,
                                              mElement: kAudioObjectPropertyElementMain)
        var v = was
        _ = AudioObjectSetPropertyData(device, &mute, 0, nil, UInt32(MemoryLayout<UInt32>.size), &v)
        done = false
    }
}
