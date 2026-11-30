import CGlassCore
import CoreWLAN
import Darwin
import Foundation

/// Wake-on-LAN (v20, ADR 0014): this Mac's network adapters go to each
/// viewer that connects, so it can wake this Mac later. A Mac on Wi-Fi
/// wakes only through a Bonjour Sleep Proxy (an Apple TV or HomePod), and
/// only with "Wake for network access" on (System Settings > Battery >
/// Options, or Energy on a desktop Mac).
public enum WakeLAN {
    /// Tells core this Mac's adapters that are up with an IPv4 address,
    /// wired first.
    public static func publish() {
        let wifi = CWWiFiClient.interfaceNames() ?? []
        var withV4 = Set<String>()
        var macs: [String: [UInt8]] = [:]
        var list: UnsafeMutablePointer<ifaddrs>?
        guard getifaddrs(&list) == 0 else { return }
        defer { freeifaddrs(list) }
        let dataOffset = MemoryLayout<sockaddr_dl>.offset(of: \sockaddr_dl.sdl_data) ?? 8
        var p = list
        while let a = p {
            p = a.pointee.ifa_next
            let name = String(cString: a.pointee.ifa_name)
            let flags = Int32(a.pointee.ifa_flags)
            guard name.hasPrefix("en"), let sa = a.pointee.ifa_addr,
                  flags & IFF_UP != 0, flags & IFF_RUNNING != 0 else { continue }
            if sa.pointee.sa_family == UInt8(AF_INET) { withV4.insert(name) }
            if sa.pointee.sa_family == UInt8(AF_LINK) {
                let raw = UnsafeRawPointer(sa)
                let dl = raw.load(as: sockaddr_dl.self)
                guard dl.sdl_alen == 6 else { continue }
                let at = dataOffset + Int(dl.sdl_nlen)
                macs[name] = (0..<6).map { raw.load(fromByteOffset: at + $0, as: UInt8.self) }
            }
        }
        let names = macs.keys.filter { withV4.contains($0) }.sorted {
            (wifi.contains($0) ? 1 : 0, $0) < (wifi.contains($1) ? 1 : 0, $1)
        }
        var out: [UInt8] = []
        for n in names.prefix(4) {
            out += macs[n] ?? []
            out.append(wifi.contains(n) ? 2 : 1)
        }
        out.withUnsafeBufferPointer { glass_set_wake_addrs($0.baseAddress, out.count / 7) }
    }
}
