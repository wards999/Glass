import AppKit

/// "Being viewed" notice on this Mac's own screens (ADR 0041): a safety net
/// for whoever is sitting at the Mac, always on while a viewer is connected.
/// A banner across the top of each screen that clicks through (the viewer's
/// clicks land under it), left out of the capture (`HostCapture` excludes
/// these windows by title), so the viewer never sees it. macOS's own
/// screen-recording indicator stays in the menu bar as well.
public enum BeingViewedNotice {
    /// The windows' title, which `HostCapture` looks for to leave them out.
    public static let title = "Glass being-viewed notice"

    private static var panels: [NSPanel] = []

    /// Main thread. `who`: the viewer's name.
    public static func show(who: String) {
        hide()
        let text = who.isEmpty
            ? "Another computer is viewing and controlling this Mac (Glass)"
            : "\u{201C}\(who)\u{201D} is viewing and controlling this Mac (Glass)"
        for screen in NSScreen.screens {
            let width: CGFloat = min(620, screen.frame.width - 40)
            let height: CGFloat = 34
            let top = screen.visibleFrame.maxY - 8
            let rect = NSRect(x: screen.frame.midX - width / 2, y: top - height, width: width, height: height)
            let p = NSPanel(contentRect: rect, styleMask: [.borderless, .nonactivatingPanel],
                            backing: .buffered, defer: false)
            p.title = title
            p.level = .screenSaver
            p.collectionBehavior = [.canJoinAllSpaces, .stationary, .fullScreenAuxiliary, .ignoresCycle]
            p.ignoresMouseEvents = true
            p.isOpaque = false
            p.backgroundColor = .clear
            p.hasShadow = true
            p.hidesOnDeactivate = false
            p.isReleasedWhenClosed = false
            let box = NSView(frame: NSRect(origin: .zero, size: rect.size))
            box.wantsLayer = true
            box.layer?.backgroundColor = NSColor(calibratedRed: 0.69, green: 0.24, blue: 0.09, alpha: 0.93).cgColor
            box.layer?.cornerRadius = 9
            let label = NSTextField(labelWithString: text)
            label.font = .boldSystemFont(ofSize: 13)
            label.textColor = .white
            label.alignment = .center
            label.lineBreakMode = .byTruncatingMiddle
            label.frame = NSRect(x: 12, y: (height - 18) / 2, width: width - 24, height: 18)
            box.addSubview(label)
            p.contentView = box
            p.orderFrontRegardless()
            panels.append(p)
        }
    }

    /// Main thread.
    public static func hide() {
        for p in panels { p.orderOut(nil) }
        panels.removeAll()
    }
}
