import AppKit
import GlassKit

/// "Files copied on QUIETPC22" with Save…: shown on this Mac when files are
/// copied on the other computer, whichever way round the session is (as
/// viewer, it's over the viewer window; as host, it's on this screen, so the
/// viewer sees it too). With Paste files “Only when pasted”, nothing comes
/// over until Save… is clicked.
/// Edit > Save Copied Files… does the same.
final class CopiedFilesPopup: NSObject {
    private var panel: NSPanel?
    private weak var sync: ClipboardSync?
    private var hideTimer: Timer?
    /// Asks where to save, then saves (App's Save Copied Files…).
    var save: () -> Void = {}

    func install() {
        ClipboardSync.onFilesOffered = { [weak self] sync, files, peer in self?.show(sync, files, peer) }
        ClipboardSync.onClosed = { [weak self] sync in
            if self?.sync === sync { self?.hide() }
        }
    }

    private func show(_ sync: ClipboardSync, _ files: [URL], _ peer: String) {
        hide()
        guard !files.isEmpty, let screen = NSScreen.main ?? NSScreen.screens.first else { return }
        self.sync = sync
        let from = peer.isEmpty ? "the other computer" : "\u{201C}\(peer)\u{201D}"
        let what = files.count == 1 ? "\u{201C}\(files[0].lastPathComponent)\u{201D}" : "\(files.count) items"
        let size = NSSize(width: 380, height: 92)
        let frame = screen.visibleFrame
        let rect = NSRect(x: frame.maxX - size.width - 16, y: frame.maxY - size.height - 16,
                          width: size.width, height: size.height)
        let p = NSPanel(contentRect: rect, styleMask: [.titled, .closable, .nonactivatingPanel, .hudWindow, .utilityWindow],
                        backing: .buffered, defer: false)
        p.title = "Copied on \(peer.isEmpty ? "the other computer" : peer)"
        p.level = .floating
        p.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary]
        p.hidesOnDeactivate = false
        p.isReleasedWhenClosed = false
        let label = NSTextField(wrappingLabelWithString: "\(what) copied on \(from). Save it on this Mac?")
        label.font = .systemFont(ofSize: 12)
        label.frame = NSRect(x: 14, y: 36, width: size.width - 28, height: 34)
        let saveButton = NSButton(title: "Save\u{2026}", target: self, action: #selector(saveClicked))
        saveButton.bezelStyle = .rounded
        saveButton.keyEquivalent = "\r"
        saveButton.frame = NSRect(x: size.width - 104, y: 6, width: 92, height: 28)
        let later = NSButton(title: "Not Now", target: self, action: #selector(laterClicked))
        later.bezelStyle = .rounded
        later.frame = NSRect(x: size.width - 200, y: 6, width: 92, height: 28)
        let box = NSView(frame: NSRect(origin: .zero, size: size))
        for v: NSView in [label, later, saveButton] { box.addSubview(v) }
        p.contentView = box
        p.orderFrontRegardless()
        panel = p
        // Out of the way after a while; Edit > Save Copied Files… still works.
        hideTimer = Timer.scheduledTimer(withTimeInterval: 60, repeats: false) { [weak self] _ in self?.hide() }
    }

    func hide() {
        hideTimer?.invalidate()
        hideTimer = nil
        panel?.orderOut(nil)
        panel = nil
    }

    @objc private func saveClicked() {
        hide()
        NSApp.activate(ignoringOtherApps: true)
        save()
    }

    @objc private func laterClicked() { hide() }
}
