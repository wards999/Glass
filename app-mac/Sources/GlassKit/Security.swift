import CGlassCore
import Foundation
import Network
import SystemConfiguration

/// This Mac's Glass identity (a key and certificate made on first run) and
/// the devices it has paired with. Stored by core in
/// ~/Library/Application Support/Glass (or `GLASS_HOME`), private to this
/// user (mode 0600). LATER: the Keychain, once builds are signed with a
/// stable certificate (the Keychain re-prompts for each ad-hoc build).
public final class GlassDevice {
    let ptr: OpaquePointer

    /// How other devices see this Mac: its Computer Name ("Simon's MacBook Air").
    public static var computerName: String {
        (SCDynamicStoreCopyComputerName(nil, nil) as String?) ?? "Mac"
    }

    /// The identity in the default folder; nil if it can't be read or created.
    public static let shared: GlassDevice? = GlassDevice(directory: nil, name: computerName)

    public init?(directory: String?, name: String) {
        let p: OpaquePointer?
        if let directory {
            p = glass_device_open(directory, name)
        } else {
            p = glass_device_open(nil, name)
        }
        guard let p else { return nil }
        ptr = p
    }

    deinit { glass_device_free(ptr) }

    /// SHA-256 of this device's certificate.
    public var fingerprint: [UInt8] {
        var fp = [UInt8](repeating: 0, count: 32)
        glass_device_fingerprint(ptr, &fp)
        return fp
    }

    /// "3f2a 91c0 77de 10ab", as the PC shows ids.
    public var fingerprintShort: String {
        let fp = fingerprint
        return stride(from: 0, to: 8, by: 2).map { String(format: "%02x%02x", fp[$0], fp[$0 + 1]) }.joined(separator: " ")
    }

    /// First 8 bytes in hex (the `fp` TXT value viewers match against).
    public var fingerprintHexPrefix: String {
        fingerprint.prefix(8).map { String(format: "%02x", $0) }.joined()
    }

    public struct Peer: Equatable {
        public let fingerprint: [UInt8]
        public let name: String
        /// GLASS_ROLE_* bits: 1 = a host this Mac views, 2 = may view this Mac.
        public let roles: UInt8
        public var isHost: Bool { roles & 1 != 0 }
        public var hex: String { fingerprint.map { String(format: "%02x", $0) }.joined() }
        /// "3f2a 91c0 77de 10ab", as `glass devices` prints it on the PC.
        public var shortID: String {
            stride(from: 0, to: 8, by: 2).map { String(format: "%02x%02x", fingerprint[$0], fingerprint[$0 + 1]) }.joined(separator: " ")
        }
    }

    public var peers: [Peer] {
        var out: [Peer] = []
        let n = glass_device_peer_count(ptr)
        for i in 0..<n {
            var fp = [UInt8](repeating: 0, count: 32)
            var name = [CChar](repeating: 0, count: 128)
            let roles = glass_device_peer(ptr, i, &fp, &name, name.count)
            if roles != 0 { out.append(Peer(fingerprint: fp, name: String(cString: name), roles: roles)) }
        }
        return out
    }

    /// Wake-on-LAN for a paired device (v20): 0 nothing known, 1 known on
    /// Wi-Fi only, 2 known with a wired adapter.
    public func wakeKnown(_ peer: Peer) -> UInt8 { glass_wake_known(ptr, peer.fingerprint) }

    /// Sends the magic packet to a paired device. Returns packets sent.
    @discardableResult
    public func wake(_ peer: Peer) -> UInt32 { glass_wake(ptr, peer.fingerprint) }

    @discardableResult
    public func forget(_ peer: Peer) -> Bool {
        glass_device_forget(ptr, peer.fingerprint)
    }

    /// The paired host whose fingerprint starts with `hexPrefix` (from discovery).
    public func pairedHost(prefix hexPrefix: String?) -> Peer? {
        guard let p = hexPrefix?.lowercased(), p.count >= 8 else { return nil }
        return peers.first { $0.isHost && $0.hex.hasPrefix(p) }
    }
}

/// A pairing in progress: the host is showing a 6-digit PIN.
public final class GlassPairing {
    private var ptr: OpaquePointer?
    public let hostName: String
    public let host: String

    /// Asks `host` to pair (it then shows a PIN). Blocks briefly; call off the main thread.
    public init(device: GlassDevice, host: String, port: UInt16) throws {
        var err: Int32 = 0
        guard let p = glass_pair_begin(device.ptr, host, port, &err) else {
            throw ConnectFailure(code: err, host: host)
        }
        ptr = p
        var buf = [CChar](repeating: 0, count: 128)
        glass_pairing_host_name(p, &buf, buf.count)
        hostName = String(cString: buf)
        self.host = host
    }

    /// Runs the PIN exchange (once). Throws `ConnectFailure` (code 8 = wrong PIN).
    public func finish(pin: String) throws {
        guard let p = ptr else { return }
        ptr = nil
        var err: Int32 = 0
        if !glass_pair_finish(p, pin, &err) {
            throw ConnectFailure(code: err, host: host)
        }
    }

    /// Tells the host to stop waiting.
    public func cancel() {
        if let p = ptr {
            ptr = nil
            glass_pairing_cancel(p)
        }
    }

    deinit { cancel() }
}

/// A Glass host found on the local network (`_glass._tcp`).
public struct DiscoveredHost: Equatable {
    public let name: String
    public let address: String
    public let port: UInt16
    /// First 8 bytes of the host's certificate fingerprint, hex (from TXT).
    public let fingerprintPrefix: String?
    public let version: String?
    /// "mac" or "windows" (older builds don't say).
    public let os: String?
    public var kind: String { os == "mac" ? "Mac" : os == "windows" ? "PC" : "?" }
}

/// Lists Glass hosts via Bonjour. Typing an address always works too; some
/// routers (client isolation, mDNS filtering) hide hosts from each other.
public final class GlassBrowser {
    /// The search that keeps running, and a fresh one asked alongside it
    /// (`askAgain`); each one's latest results (main queue).
    private var browser: NWBrowser?
    private var fresh: NWBrowser?
    private var results: [ObjectIdentifier: Set<NWBrowser.Result>] = [:]
    /// The last full record per device name (main queue).
    private var known: [String: DiscoveredHost] = [:]
    /// Devices that just dropped out of the list, and when (main queue).
    /// Windows announces a Glass PC with the cache-flush bit on the shared
    /// `_glass._tcp` entry (seen on the wire from QUIETPC22, 2026-11-30;
    /// RFC 6762 forbids it on shared records), so macOS throws away every
    /// other PC's entry until it next asks: QUIETPC vanished for about 5
    /// minutes whenever QUIETPC22 started sharing. A device that drops out
    /// stays listed for `graceSeconds` while the list is asked for again (a
    /// fresh search sends a query, which the PC answers correctly).
    private var vanished: [String: Date] = [:]
    private var lastAsk = Date.distantPast
    /// Asks the network afresh every minute. A PC's announcement can be lost
    /// (multicast over a mesh's wireless link: QUIETPC after its service was
    /// updated, 2026-11-30), and macOS then only asks again on its own ever
    /// longer schedule, so the PC stayed off the list. A device that is
    /// still there answers at once; one that isn't gets the usual grace.
    ///
    /// The running search is never thrown away for the fresh one unless the
    /// fresh one finds something (2026-12-01, m5-test71: replacing it every
    /// minute, and a second after any device dropped out, left the list
    /// empty until Glass was restarted: macOS stops answering a search
    /// that is restarted too often). At most one fresh search every
    /// `askEvery` seconds.
    private var refresh: Timer?
    private let graceSeconds: TimeInterval = 45
    private let askEvery: TimeInterval = 20
    /// What macOS says about the search when it isn't simply running
    /// ("" when it is), for the empty list.
    public private(set) var note = ""
    public var onChange: (([DiscoveredHost]) -> Void)?

    public init() {}

    public func start() {
        guard browser == nil else { return }
        browser = makeBrowser()
        refresh?.invalidate()
        refresh = Timer.scheduledTimer(withTimeInterval: 60, repeats: true) { [weak self] _ in
            self?.askAgain()
        }
    }

    private func makeBrowser() -> NWBrowser {
        let b = NWBrowser(for: .bonjourWithTXTRecord(type: "_glass._tcp", domain: nil), using: .tcp)
        let id = ObjectIdentifier(b)
        b.browseResultsChangedHandler = { [weak self] r, _ in
            guard let self else { return }
            self.results[id] = r
            self.update()
        }
        b.stateUpdateHandler = { [weak self, weak b] state in
            guard let self, let b else { return }
            switch state {
            case .ready:
                if b === self.browser { self.note = "" }
            case .waiting(let e):
                if b === self.browser { self.note = "macOS says the search is waiting: \(e.localizedDescription)" }
            case .failed(let e):
                // A failed search is no use: start another (rate-limited).
                if b === self.browser {
                    self.note = "macOS stopped the search: \(e.localizedDescription)"
                    self.results[id] = nil
                    b.cancel()
                    self.browser = nil
                    DispatchQueue.main.asyncAfter(deadline: .now() + 5) { [weak self] in
                        guard let self, self.refresh != nil, self.browser == nil else { return }
                        self.browser = self.makeBrowser()
                    }
                } else if b === self.fresh {
                    self.dropFresh()
                }
            default:
                break
            }
            self.update()
        }
        b.start(queue: .main)
        return b
    }

    private func update() {
        // Both searches' devices while a fresh one runs alongside.
        var all = Set<NWBrowser.Result>()
        for r in results.values { all.formUnion(r) }
        // A device still listed but whose record came without its address
        // (the TXT can lag) keeps the last full one.
        var hosts: [DiscoveredHost] = []
        var seen = Set<String>()
        for r in all {
            guard case let .service(name, _, _, _) = r.endpoint, !seen.contains(name) else { continue }
            seen.insert(name)
            if case let .bonjour(txt) = r.metadata, let ip = txt["ip"] {
                let port = txt["port"].flatMap { UInt16($0) } ?? GlassClient.defaultPort
                let h = DiscoveredHost(name: name, address: ip, port: port, fingerprintPrefix: txt["fp"],
                                       version: txt["v"], os: txt["os"])
                known[name] = h
                hosts.append(h)
            } else if let h = known[name] {
                hosts.append(h)
            }
        }
        // Dropped out: kept a while as the list is asked for again; gone
        // for good after that.
        let now = Date()
        for name in seen { vanished[name] = nil }
        for (name, h) in known where !seen.contains(name) {
            let since = vanished[name] ?? now
            vanished[name] = since
            if now.timeIntervalSince(since) < graceSeconds { hosts.append(h) }
        }
        vanished = vanished.filter { now.timeIntervalSince($0.value) < graceSeconds }
        known = known.filter { seen.contains($0.key) || vanished[$0.key] != nil }
        if !vanished.isEmpty {
            DispatchQueue.main.asyncAfter(deadline: .now() + 1) { [weak self] in self?.askAgain() }
        }
        onChange?(hosts.sorted { $0.name < $1.name })
    }

    /// A fresh search alongside the running one: macOS queries the network
    /// instead of trusting what it threw away. After 10 s the fresh one
    /// takes over if it found anything; otherwise it goes and the running
    /// one stays.
    private func askAgain() {
        guard refresh != nil, fresh == nil, Date().timeIntervalSince(lastAsk) >= askEvery else { return }
        lastAsk = Date()
        let f = makeBrowser()
        fresh = f
        DispatchQueue.main.asyncAfter(deadline: .now() + 10) { [weak self, weak f] in
            guard let self, let f, f === self.fresh else { return }
            let found = !(self.results[ObjectIdentifier(f)] ?? []).isEmpty
            if found || self.browser == nil {
                if let old = self.browser {
                    self.results[ObjectIdentifier(old)] = nil
                    old.cancel()
                }
                self.browser = f
                self.fresh = nil
                if found { self.note = "" }
            } else {
                self.dropFresh()
            }
            self.update()
        }
    }

    private func dropFresh() {
        guard let f = fresh else { return }
        results[ObjectIdentifier(f)] = nil
        f.cancel()
        fresh = nil
    }

    public func stop() {
        refresh?.invalidate()
        refresh = nil
        dropFresh()
        if let b = browser {
            results[ObjectIdentifier(b)] = nil
            b.cancel()
        }
        browser = nil
        vanished = [:]
    }
}
