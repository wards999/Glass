import CGlassCore
import CoreVideo
import Foundation

/// The scorecard's scoring in the Mac viewer (ADR 0033, m5-test159): the
/// same core code the Windows viewer runs (`glass_score_*`), fed from the
/// decode thread (frames, pictures), the present handler (on-screen times)
/// and the display link (`tick`: delay key, file copies). Thread-safe.
public final class ScorecardRun {
    private let lock = NSLock()
    private var s: OpaquePointer?
    private let client: GlassClient
    public private(set) var width: Int, height: Int

    public init(client: GlassClient, width: Int, height: Int, fps: Int) {
        self.client = client
        self.width = width
        self.height = height
        s = glass_score_new(UInt32(width), UInt32(height), UInt32(max(fps, 1)))
    }

    deinit { glass_score_free(s) }

    /// Whether the scene's start was seen (its size is fixed from then).
    public var started: Bool { lock.withLock { s.map { glass_score_started($0) } ?? false } }

    /// A stream of another size before the scene started: score that one.
    public func resize(width: Int, height: Int, fps: Int) {
        lock.withLock {
            guard (width, height) != (self.width, self.height), let old = s, !glass_score_started(old) else { return }
            glass_score_free(old)
            s = glass_score_new(UInt32(width), UInt32(height), UInt32(max(fps, 1)))
            self.width = width
            self.height = height
        }
    }

    /// Every refresh: true once the scorecard is done.
    public func tick(nowUs: UInt64) -> Bool {
        lock.withLock {
            guard let s else { return false }
            return client.withHandle(false) { glass_score_tick(s, $0, nowUs) }
        }
    }

    /// A frame arrived (decode thread): its capture time here (0 unknown).
    public func frame(captureUs: UInt64, encodeUs: UInt32, lastPacketUs: UInt64) {
        lock.withLock { if let s { glass_score_frame(s, captureUs, encodeUs, lastPacketUs) } }
    }

    /// Its decoded picture, when the scorecard wants it (a few per second:
    /// reading the luma plane costs a few ms at 2560x1440).
    public func picture(captureUs: UInt64, _ pb: CVPixelBuffer) {
        lock.lock()
        defer { lock.unlock() }
        guard let s, captureUs > 0, glass_score_wants_picture(s, captureUs),
              CVPixelBufferGetPlaneCount(pb) >= 1 else { return }
        CVPixelBufferLockBaseAddress(pb, .readOnly)
        defer { CVPixelBufferUnlockBaseAddress(pb, .readOnly) }
        guard let y = CVPixelBufferGetBaseAddressOfPlane(pb, 0) else { return }
        glass_score_picture(s, captureUs, y.assumingMemoryBound(to: UInt8.self),
                            CVPixelBufferGetBytesPerRowOfPlane(pb, 0),
                            UInt32(CVPixelBufferGetWidthOfPlane(pb, 0)),
                            UInt32(CVPixelBufferGetHeightOfPlane(pb, 0)))
    }

    /// The frame captured at `captureUs` was on screen at `shownUs`.
    public func presented(captureUs: UInt64, shownUs: UInt64, inputSeq: UInt32) {
        lock.withLock {
            guard let s else { return }
            client.withHandle(()) { glass_score_presented(s, $0, captureUs, shownUs, inputSeq) }
        }
    }

    /// The report, as the Windows viewer prints it.
    public func report(_ what: String) -> String {
        lock.withLock {
            guard let s else { return "" }
            let n = glass_score_report(s, what, nil, 0)
            var buf = [CChar](repeating: 0, count: n + 1)
            glass_score_report(s, what, &buf, buf.count)
            return String(cString: buf)
        }
    }
}
