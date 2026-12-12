import Foundation
import IOKit

/// This Mac's power draw over a session (m5-test171: a day of tests took
/// the battery from 80 % to 40 %, and Activity Monitor's figure has no
/// units). On battery, what the battery gives (its voltage times its
/// current); on the charger, what the whole Mac takes in. Sampled every
/// 2 s on its own queue, never on a hot path; nothing on a Mac without a
/// battery.
public final class PowerMeter {
    private let q = DispatchQueue(label: "glass.power", qos: .utility)
    private var timer: DispatchSourceTimer?
    private var batterySum = 0.0, batteryN = 0, batteryMax = 0.0
    private var chargerSum = 0.0, chargerN = 0, chargerMax = 0.0
    private var firstPct: Int?, lastPct: Int?
    private let started = Date()
    private var stopped: Date?

    public init() {
        let t = DispatchSource.makeTimerSource(queue: q)
        t.schedule(deadline: .now(), repeating: 2)
        t.setEventHandler { [weak self] in self?.sample() }
        t.resume()
        timer = t
    }

    deinit { timer?.cancel() }

    /// Stops sampling (the session ended); the summary keeps what it had.
    public func stop() {
        q.sync {
            timer?.cancel()
            timer = nil
            if stopped == nil { stopped = Date() }
        }
    }

    private func sample() {
        guard let r = Self.read() else { return }
        if firstPct == nil { firstPct = r.pct }
        lastPct = r.pct
        guard r.watts > 0 else { return }
        if r.battery {
            batterySum += r.watts; batteryN += 1; batteryMax = max(batteryMax, r.watts)
        } else {
            chargerSum += r.watts; chargerN += 1; chargerMax = max(chargerMax, r.watts)
        }
    }

    /// "  power (this Mac): ..." for the session's log.
    public func summary() -> String {
        q.sync {
            let secs = (stopped ?? Date()).timeIntervalSince(started)
            var parts: [String] = []
            if batteryN > 0 {
                parts.append(String(format: "on battery %.1f W on average, highest %.1f W", batterySum / Double(batteryN), batteryMax))
            }
            if chargerN > 0 {
                parts.append(String(format: "on the charger the whole Mac took %.1f W on average, highest %.1f W", chargerSum / Double(chargerN), chargerMax))
            }
            if parts.isEmpty { return "  power (this Mac): not known (no battery reading)" }
            var s = "  power (this Mac, m5-test171): " + parts.joined(separator: "; ") + String(format: " over %.0f s", secs)
            if let a = firstPct, let b = lastPct, a >= 0, b >= 0, a <= 100, b <= 100 {
                s += " | battery \(a) % -> \(b) %"
            }
            return s
        }
    }

    private struct Reading {
        var watts: Double
        var battery: Bool
        var pct: Int
    }

    private static func read() -> Reading? {
        let svc = IOServiceGetMatchingService(kIOMainPortDefault, IOServiceMatching("AppleSmartBattery"))
        guard svc != 0 else { return nil }
        defer { IOObjectRelease(svc) }
        func prop(_ k: String) -> Any? {
            IORegistryEntryCreateCFProperty(svc, k as CFString, kCFAllocatorDefault, 0)?.takeRetainedValue()
        }
        func num(_ k: String) -> NSNumber? { prop(k) as? NSNumber }
        let external = num("ExternalConnected")?.boolValue ?? false
        let pct = num("CurrentCapacity")?.intValue ?? -1
        if external {
            // Apple silicon: what the Mac takes in from the charger, mW.
            let t = prop("PowerTelemetryData") as? [String: Any]
            let mw = (t?["SystemPowerIn"] as? NSNumber)?.doubleValue ?? 0
            return Reading(watts: mw / 1000, battery: false, pct: pct)
        }
        guard let mv = num("Voltage")?.doubleValue else { return nil }
        let amps = num("InstantAmperage") ?? num("Amperage")
        let ma = amps.map { Double(Int64(truncatingIfNeeded: $0.int64Value)) } ?? 0
        // Negative while discharging.
        return Reading(watts: max(-ma, 0) * mv / 1e6, battery: true, pct: pct)
    }
}
