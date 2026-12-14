import AppKit
import CGlassCore
import Foundation

/// Updates on request (ADR 0044), the Mac side: Glass > Check for Updates…
/// asks GitHub for the newest release; "Update Now" downloads the dmg,
/// checks it against the SHA-256 GitHub publishes for it, replaces this
/// Glass.app and relaunches. Nothing is fetched or installed on its own.
@MainActor
final class Updater {
    /// Removes what an update that failed part-way left beside Glass.app:
    /// the hidden `.Glass-old.app` (if deleting it failed) and a staged
    /// `.Glass-<tag>.app` (if its check failed) (m5-test173).
    static func tidy() {
        let app = Bundle.main.bundleURL
        guard app.pathExtension == "app" else { return }
        let parent = app.deletingLastPathComponent()
        let fm = FileManager.default
        guard let names = try? fm.contentsOfDirectory(atPath: parent.path) else { return }
        for n in names where n.hasPrefix(".Glass-") && n.hasSuffix(".app") {
            try? fm.removeItem(at: parent.appendingPathComponent(n))
        }
    }

    static let shared = Updater()
    private var busy = false

    func check() {
        guard !busy else { return }
        busy = true
        Task {
            defer { busy = false }
            let current = String(cString: glass_core_build())
            do {
                guard let pick = try await newest() else {
                    alert("\(current) is the newest build.", "Glass never updates by itself; check again here whenever you like.")
                    return
                }
                let a = NSAlert()
                a.messageText = "\(pick.tag) is available"
                a.informativeText = "This is \(current). Update Now downloads it from GitHub, checks it, replaces Glass and reopens it. Any session ends."
                a.addButton(withTitle: "Update Now")
                a.addButton(withTitle: "Later")
                NSApp.activate(ignoringOtherApps: true)
                guard a.runModal() == .alertFirstButtonReturn else { return }
                try await install(pick)
            } catch {
                alert("Not updated", error.localizedDescription)
            }
        }
    }

    private struct Pick { let tag: String; let url: URL; let sha256: String }

    private struct Failure: LocalizedError {
        let errorDescription: String?
        init(_ s: String) { errorDescription = s }
    }

    private func newest() async throws -> Pick? {
        var req = URLRequest(url: URL(string: "https://api.github.com/repos/wards999/Glass/releases?per_page=20")!)
        req.setValue("application/vnd.github+json", forHTTPHeaderField: "Accept")
        req.setValue("Glass-updater", forHTTPHeaderField: "User-Agent")
        req.timeoutInterval = 20
        let (data, _) = try await URLSession.shared.data(for: req)
        let json = String(decoding: data, as: UTF8.self)
        var buf = [CChar](repeating: 0, count: 2048)
        let r = glass_update_pick(json, true, &buf, buf.count)
        let text = String(cString: buf)
        if r < 0 { throw Failure(text) }
        if r == 0 { return nil }
        let parts = text.split(separator: "\n").map(String.init)
        guard parts.count == 3, let url = URL(string: parts[1]) else { throw Failure("GitHub's answer wasn't usable") }
        return Pick(tag: parts[0], url: url, sha256: parts[2])
    }

    private func install(_ pick: Pick) async throws {
        let app = Bundle.main.bundleURL
        guard app.pathExtension == "app" else {
            throw Failure("this Glass isn't running from Glass.app (\(app.path)); install the dmg by hand")
        }
        let parent = app.deletingLastPathComponent()
        guard FileManager.default.isWritableFile(atPath: parent.path) else {
            throw Failure("macOS doesn't let Glass replace itself in \(parent.path); open the dmg from GitHub and drag Glass there instead")
        }
        // Download.
        let (tmp, _) = try await URLSession.shared.download(from: pick.url)
        let fm = FileManager.default
        let work = fm.temporaryDirectory.appendingPathComponent("glass-update-\(pick.tag)")
        try? fm.removeItem(at: work)
        try fm.createDirectory(at: work, withIntermediateDirectories: true)
        defer { try? fm.removeItem(at: work) }
        let dmg = work.appendingPathComponent("Glass-mac-\(pick.tag).dmg")
        try fm.moveItem(at: tmp, to: dmg)
        // Check.
        var hash = [CChar](repeating: 0, count: 80)
        guard glass_sha256_file(dmg.path, &hash, hash.count) == 0 else { throw Failure("couldn't read the download") }
        let got = String(cString: hash)
        guard got == pick.sha256 else {
            throw Failure("the download doesn't match GitHub's fingerprint for it (got \(got.prefix(12)), expected \(pick.sha256.prefix(12))): not installed")
        }
        // Open the dmg and copy Glass.app next to this one, then swap.
        let mount = work.appendingPathComponent("mnt")
        try run("/usr/bin/hdiutil", ["attach", dmg.path, "-nobrowse", "-readonly", "-mountpoint", mount.path])
        defer { _ = try? run("/usr/bin/hdiutil", ["detach", mount.path, "-force"]) }
        let newApp = mount.appendingPathComponent("Glass.app")
        guard fm.fileExists(atPath: newApp.path) else { throw Failure("the dmg has no Glass.app") }
        let staged = parent.appendingPathComponent(".Glass-\(pick.tag).app")
        try? fm.removeItem(at: staged)
        try run("/usr/bin/ditto", [newApp.path, staged.path])
        // Same code-signing identity, so macOS keeps Screen Recording and
        // Accessibility; refuse anything that doesn't verify.
        try run("/usr/bin/codesign", ["--verify", "--deep", "--strict", staged.path])
        let old = parent.appendingPathComponent(".Glass-old.app")
        try? fm.removeItem(at: old)
        try fm.moveItem(at: app, to: old)
        do {
            try fm.moveItem(at: staged, to: app)
        } catch {
            try? fm.moveItem(at: old, to: app)
            throw error
        }
        try? fm.removeItem(at: old)
        // Reopen once this one has quit.
        let p = Process()
        p.executableURL = URL(fileURLWithPath: "/bin/sh")
        p.arguments = ["-c", "while kill -0 \(getpid()) 2>/dev/null; do sleep 0.2; done; /usr/bin/open \"$0\"", app.path]
        try p.run()
        NSApp.terminate(nil)
    }

    @discardableResult
    private func run(_ tool: String, _ args: [String]) throws -> Int32 {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: tool)
        p.arguments = args
        p.standardOutput = FileHandle.nullDevice
        p.standardError = FileHandle.nullDevice
        try p.run()
        p.waitUntilExit()
        if p.terminationStatus != 0 {
            throw Failure("\((tool as NSString).lastPathComponent) failed (exit \(p.terminationStatus))")
        }
        return p.terminationStatus
    }

    private func alert(_ title: String, _ text: String) {
        let a = NSAlert()
        a.messageText = title
        a.informativeText = text
        NSApp.activate(ignoringOtherApps: true)
        a.runModal()
    }
}
