import CGlassCore
import Foundation

/// The send-timing lock (v20, core `phaselock`): where frames come ready
/// against this screen's present deadlines, and how far the host should
/// move its sending so they come ready a safe margin before one.
public final class PhaseLock {
    private let p: OpaquePointer

    public init(screenHz: Int) {
        p = glass_phaselock_new(UInt32(max(screenHz, 1)))
    }

    deinit { glass_phaselock_free(p) }

    /// A frame was ready at `readyUs`; the refresh it went to had its
    /// present deadline at `deadlineUs` (`GlassClock` µs).
    public func landed(readyUs: UInt64, deadlineUs: UInt64) {
        glass_phaselock_landed(p, readyUs, deadlineUs)
    }

    /// Once a second: (period ns, shift µs) to send the host, if anything.
    public func advise(nowUs: UInt64) -> (UInt32, Int32)? {
        var period: UInt32 = 0
        var shift: Int32 = 0
        return glass_phaselock_advise(p, nowUs, &period, &shift) ? (period, shift) : nil
    }
}
