import CGlassCore
import CoreVideo
import Foundation
import VideoToolbox

/// The Mac's HEVC encoder on the scorecard's still text (m5-test161): what
/// each setting gives in bytes and sharpness (luma PSNR against the picture
/// encoded), 4:2:0 and 4:4:4. A Mac host's 4:4:4 scorecard stopped at
/// 40.8 dB with ~250 KB quality frames; this shows which setting, if any,
/// makes VideoToolbox spend the bits. Run after a session that asks for it
/// (`--try encodetest=1`) or with `GlassMac encode-test`.
public enum EncodeTest {
    public static func run(width: Int, height: Int) -> String {
        var out = ["encoder test (m5-test166): the scorecard's still text, \(width)x\(height), luma PSNR against what was encoded"]
        for c444 in [false, true] {
            out.append(c444 ? "4:4:4:" : "4:2:0:")
            for v in variants {
                out.append("  " + one(width: width, height: height, chroma444: c444, v))
            }
            for mode in [0, 3, 4, 5, 6] {
                out.append("  " + fresh(width: width, height: height, chroma444: c444, mode: mode))
            }
        }
        return out.joined(separator: "\n") + "\n"
    }

    /// The settings tried. `props`: set on the session after the encoder's
    /// own; `quality`: a quality frame (maxQP, topQuality) after the first.
    private struct Variant {
        let name: String
        var bitrate = 40_000_000
        var props: [(CFString, CFTypeRef)] = []
        var quality: (Int, Bool)?
        /// `encodeQuality`'s method (`macquality`, m5-test162).
        var method = 0
    }

    private static var variants: [Variant] { [
        Variant(name: "as a session: keyframe at 40 Mbps"),
        Variant(name: "then a quality frame, QP cap 16", quality: (16, false)),
        Variant(name: "then a quality frame, QP cap 16 + Quality 1.0", quality: (16, true)),
        Variant(name: "then a quality keyframe, 400 Mbps, quality over speed (macquality=1)", quality: (16, false), method: 1),
        Variant(name: "then three quality frames (macquality=2)", quality: (16, false), method: 2),
        Variant(name: "keyframe at 400 Mbps", bitrate: 400_000_000),
        Variant(name: "keyframe, no data-rate cap, 400 Mbps", bitrate: 400_000_000,
                props: [(kVTCompressionPropertyKey_DataRateLimits, [NSNumber(value: 1_000_000_000), NSNumber(value: 1)] as CFArray)]),
        Variant(name: "keyframe, quality over speed + Quality 1.0, 400 Mbps", bitrate: 400_000_000,
                props: [(kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality, kCFBooleanFalse!),
                        (kVTCompressionPropertyKey_Quality, NSNumber(value: 1.0)),
                        (kVTCompressionPropertyKey_DataRateLimits, [NSNumber(value: 1_000_000_000), NSNumber(value: 1)] as CFArray)]),
        Variant(name: "keyframe, max frame QP 16, no data-rate cap, 400 Mbps", bitrate: 400_000_000,
                props: [(kVTCompressionPropertyKey_MaxAllowedFrameQP, NSNumber(value: 16)),
                        (kVTCompressionPropertyKey_DataRateLimits, [NSNumber(value: 1_000_000_000), NSNumber(value: 1)] as CFArray)]),
    ] }

    private static func one(width: Int, height: Int, chroma444: Bool, _ v: Variant) -> String {
        guard let pb = scenePicture(width: width, height: height, chroma444: chroma444) else { return "\(v.name): no picture" }
        do {
            let enc = try HEVCEncoder(.init(width: width, height: height, fps: 60, bitrate: v.bitrate, chroma444: chroma444))
            for (k, val) in v.props { enc.debugSet(k, val) }
            let dec = HEVCDecoder(chroma444: chroma444)
            var last: (bytes: Int, db: Double?) = (0, nil)
            var qualityBytes = 0
            func output(_ au: UnsafeRawBufferPointer, _: Bool, _: UInt64) {
                let pic = try? dec.decode(au)
                last = (au.count, pic.flatMap { QualityProbe.psnr(pb, $0)?.y })
                qualityBytes += au.count
            }
            let t0 = GlassClock.nowUs()
            try enc.encode(pb, ptsUs: 1_000, keyframe: true, output: output)
            let first = last
            var line = String(format: "%@: keyframe %ld KB, %@", v.name, first.bytes / 1024, db(first.db))
            if let (qp, top) = v.quality {
                qualityBytes = 0
                try enc.encodeQuality(pb, ptsUs: 17_667, maxQP: qp, topQuality: top, method: v.method, output: output)
                line += String(format: " | quality frame%@ %ld KB, %@ (cap taken: %@)", v.method == 2 ? "s" : "",
                               qualityBytes / 1024, db(last.db),
                               enc.qpCapTaken.map { $0 ? "yes" : "no" } ?? "?")
            }
            let chroma = enc.producedChroma.map { $0 == 3 ? "4:4:4" : "4:2:0" } ?? "?"
            return line + String(format: " | coded %@, hardware %@, %.0f ms", chroma, enc.usingHardware ? "yes" : "no",
                                 Double(GlassClock.nowUs() - t0) / 1000)
        } catch {
            return "\(v.name): \(error)"
        }
    }

    /// `macquality=3` (m5-test163): a session made at the quality settings
    /// encodes the still picture as its keyframe, then relaxes to 40 Mbps
    /// and encodes five scrolled pictures (do they come back to normal size?).
    /// m5-test165: `mode` as `HEVCEncoder.forQuality`'s, and each frame's
    /// encode time (without the test's own decode and compare).
    private static func fresh(width: Int, height: Int, chroma444: Bool, mode: Int) -> String {
        let name = mode == 0 ? "reference: an ordinary session's keyframe, then 5 scrolled frames"
            : "a fresh quality session's keyframe (macquality=\(mode)), then 5 scrolled frames at 40 Mbps"
        guard let still = scenePicture(width: width, height: height, chroma444: chroma444) else { return "\(name): no picture" }
        do {
            let enc = try HEVCEncoder.forQuality(.init(width: width, height: height, fps: 60, bitrate: 40_000_000,
                                                      chroma444: chroma444), mode: mode)
            let dec = HEVCDecoder(chroma444: chroma444)
            var source = still
            var last: (bytes: Int, db: Double?) = (0, nil)
            var ours: UInt64 = 0 // time in the decode and compare
            func output(_ au: UnsafeRawBufferPointer, _: Bool, _: UInt64) {
                let d0 = GlassClock.nowUs()
                let pic = try? dec.decode(au)
                last = (au.count, pic.flatMap { QualityProbe.psnr(source, $0)?.y })
                ours += GlassClock.nowUs() - d0
            }
            func timed(_ body: () throws -> Void) rethrows -> Double {
                ours = 0
                let t0 = GlassClock.nowUs()
                try body()
                return Double(GlassClock.nowUs() - t0 - min(ours, GlassClock.nowUs() - t0)) / 1000
            }
            let made = try timed { try enc.encode(still, ptsUs: 1_000, keyframe: true, output: output) }
            let key = last
            if mode != 0 { enc.relax(to: 40_000_000) }
            var sizes: [Int] = []
            var times: [String] = []
            let motion = UInt64(GLASS_WARMUP_US) + UInt64(GLASS_CARDS) * UInt64(GLASS_CARD_US)
            for k in 0..<5 {
                guard let pb = scenePicture(width: width, height: height, chroma444: chroma444,
                                            t: motion + UInt64(k) * 16_667) else { break }
                source = pb
                let ms = try timed { try enc.encode(pb, ptsUs: 17_667 + UInt64(k) * 16_667, keyframe: false, output: output) }
                sizes.append(last.bytes / 1024)
                times.append(String(format: "%.1f", ms))
            }
            return String(format: "%@: keyframe %ld KB, %@ in %.0f ms | then %@ KB in %@ ms, the last %@",
                          name, key.bytes / 1024, db(key.db), made,
                          sizes.map(String.init).joined(separator: ", "), times.joined(separator: ", "), db(last.db))
        } catch {
            return "\(name): \(error)"
        }
    }

    private static func db(_ d: Double?) -> String { d.map { String(format: "%.1f dB", $0) } ?? "not decoded" }

    /// The scorecard's first still card, drawn as the host draws it.
    private static func scenePicture(width: Int, height: Int, chroma444: Bool,
                                     t: UInt64 = UInt64(GLASS_WARMUP_US) + UInt64(GLASS_CARD_US) / 2) -> CVPixelBuffer? {
        guard let scene = glass_scene_new(UInt32(width), UInt32(height)) else { return nil }
        defer { glass_scene_free(scene) }
        let attrs: [CFString: Any] = [kCVPixelBufferIOSurfacePropertiesKey: [CFString: Any]() as CFDictionary]
        var pb: CVPixelBuffer?
        let format = chroma444 ? kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange : kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
        guard CVPixelBufferCreate(nil, width, height, format, attrs as CFDictionary, &pb) == kCVReturnSuccess, let pb else { return nil }
        CVPixelBufferLockBaseAddress(pb, [])
        defer { CVPixelBufferUnlockBaseAddress(pb, []) }
        if let y = CVPixelBufferGetBaseAddressOfPlane(pb, 0) {
            glass_scene_fill(scene, t, 60, false, y.assumingMemoryBound(to: UInt8.self), CVPixelBufferGetBytesPerRowOfPlane(pb, 0))
        }
        if let uv = CVPixelBufferGetBaseAddressOfPlane(pb, 1) {
            memset(uv, 128, CVPixelBufferGetBytesPerRowOfPlane(pb, 1) * CVPixelBufferGetHeightOfPlane(pb, 1))
        }
        return pb
    }
}
