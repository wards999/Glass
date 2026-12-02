import AppKit

/// The viewer's drop-down control bar (M3d), as on the Windows viewer: click
/// the floating handle near the top and it appears. One-click view and colour
/// switches, full screen, stats, key style, pin, disconnect and a status line.
/// Controls never take keyboard focus, so typing keeps going to the host.
final class ControlBar: NSVisualEffectView {
    enum Command {
        case view(UInt8), colour(Bool), fullScreen, stats, pcKeys, testLink, gameMouse, disconnect
        /// HID keys to press in order and release in reverse (the Keys menu).
        case keys([UInt8])
        /// The Rate menu (v19): at most this many frames a second, 0 none.
        case rate(UInt16)
        /// The Sound menu (v21): on or off, and the volume (%).
        case sound(Bool)
        case volume(Int)
    }

    var onCommand: (Command) -> Void = { _ in }
    private(set) var pinned = false
    private let views = NSSegmentedControl()
    private let colour = NSSegmentedControl()
    private let full = NSButton()
    private let stats = NSButton()
    /// Game mouse allowed for this session (a trial; ⌃⌥⌘M).
    private let gameMouse = NSButton()
    private let pin = NSButton()
    /// The Keys menu: shortcuts macOS keeps for itself, sent to the host on
    /// a click (as on the Windows viewer, ADR 0029).
    private let keysMenu = NSPopUpButton(frame: .zero, pullsDown: true)
    private var keySets: [[UInt8]] = []
    /// The Rate menu: this screen's refresh, half or a third (even
    /// fractions: each frame on screen for whole refreshes).
    private let rateMenu = NSPopUpButton(frame: .zero, pullsDown: true)
    private var rates: [UInt16] = []
    private static let rateTag = 200
    /// The Sound menu (v21): on, off, the volume.
    private let soundMenu = NSPopUpButton(frame: .zero, pullsDown: true)
    private static let soundTag = 300
    private static let volumes = [100, 75, 50, 25, 10]
    private static let shortcutTag = 100
    /// The weak-link test mode (M5), orange while on.
    private let testLink = NSButton()
    private let status = NSTextField(labelWithString: "")
    /// The status line's own text; while the pointer is over a control, the
    /// line says what that control does instead (as on the Windows viewer).
    private var statusText = ""
    /// Controls and what they do; a segmented control's says per segment.
    private var descriptions: [(NSView, (Int) -> String?)] = []
    /// Segment index -> view mode: Fit, More space, Larger, host's screen
    /// (only the host's screen when the host can't do the others).
    private let modes: [UInt8]

    init(hostIsMac: Bool, viewsOK: Bool, fullColourOK: Bool) {
        // Views the host can't do at all are left out (a PC host shares only
        // its own screen until it gets a virtual display, M7).
        modes = viewsOK ? [1, 2, 3, 0] : [0]
        super.init(frame: .zero)
        material = .hudWindow
        blendingMode = .withinWindow
        state = .active
        wantsLayer = true
        // Floats under the handle: rounded all round.
        layer?.cornerRadius = 8

        views.segmentStyle = .rounded
        // Equal segments, so the pointer's segment is easy to tell (the
        // description line).
        views.segmentDistribution = .fillEqually
        let hostScreen = hostIsMac ? "Mac's screen" : "PC's screen"
        let labels = viewsOK ? ["Fit", "More space", "Larger", hostScreen] : [hostScreen]
        views.segmentCount = labels.count
        for (i, label) in labels.enumerated() { views.setLabel(label, forSegment: i) }
        if !viewsOK {
            views.toolTip = "This host shares only its own screen for now; more views come in a later update."
        }
        views.trackingMode = .selectOne
        views.target = self
        views.action = #selector(viewChanged)

        colour.segmentStyle = .rounded
        colour.segmentCount = 2
        colour.segmentDistribution = .fillEqually
        colour.setLabel("Fast", forSegment: 0)
        colour.setLabel("Full colour", forSegment: 1)
        colour.setToolTip("4:2:0: the lowest lag", forSegment: 0)
        colour.setToolTip("4:4:4: exact colour, sharper coloured text", forSegment: 1)
        colour.setEnabled(fullColourOK, forSegment: 1)
        colour.trackingMode = .selectOne
        colour.target = self
        colour.action = #selector(colourChanged)

        func button(_ b: NSButton, _ title: String, _ action: Selector, toggle: Bool = false) {
            b.title = title
            b.bezelStyle = .rounded
            b.setButtonType(toggle ? .pushOnPushOff : .momentaryPushIn)
            b.target = self
            b.action = action
        }
        button(full, "Full screen", #selector(fullTapped))
        // HID usages: Ctrl, Shift, Alt/⌥, GUI (⌘ / Win), and keys.
        let ctrl: UInt8 = 0xE0, shift: UInt8 = 0xE1, alt: UInt8 = 0xE2, gui: UInt8 = 0xE3
        let tab: UInt8 = 0x2B, esc: UInt8 = 0x29, space: UInt8 = 0x2C, up: UInt8 = 0x52
        let entries: [(String, [UInt8])] = hostIsMac ? [
            ("Spotlight  (⌘Space)", [gui, space]),
            ("Switch apps  (⌘Tab)", [gui, tab]),
            ("Mission Control  (⌃↑)", [ctrl, up]),
            ("Screenshot  (⌘⇧4)", [gui, shift, 0x21]),
            ("Force Quit  (⌘⌥Esc)", [gui, alt, esc]),
        ] : [
            ("Start  (Win)", [gui]),
            ("Switch apps  (Alt+Tab)", [alt, tab]),
            ("Show desktop  (Win+D)", [gui, 0x07]),
            ("File Explorer  (Win+E)", [gui, 0x08]),
            ("Screenshot  (Win+Shift+S)", [gui, shift, 0x16]),
            // The Glass service on the PC asks Windows for it.
            ("Ctrl+Alt+Del  (needs the Glass service)", [ctrl, alt, 0x4C]),
        ]
        keysMenu.bezelStyle = .rounded
        keysMenu.addItem(withTitle: "Keys") // a pull-down's title item
        // How ⌘ and ⌃ act with a PC is a lasting preference, in the app's
        // Connection menu ("PC-Style Modifiers"), not the bar: a "PC keys"
        // toggle beside the Keys menu confused.
        for (i, (title, keys)) in entries.enumerated() {
            keysMenu.addItem(withTitle: title)
            keysMenu.lastItem?.tag = Self.shortcutTag + i
            keySets.append(keys)
        }
        keysMenu.target = self
        keysMenu.action = #selector(keysChosen)
        keysMenu.toolTip = hostIsMac
            ? "Shortcuts this Mac keeps for itself, sent to the other Mac."
            : "Windows shortcuts sent to the PC on a click. Ctrl+Alt+Del needs the Glass service on the PC (unattended access) and a Windows setting there; the service's log says which."

        let hz = max(UInt16(NSScreen.main?.maximumFramesPerSecond ?? 60), 30)
        rateMenu.bezelStyle = .rounded
        rateMenu.addItem(withTitle: "Rate")
        for d: UInt16 in [1, 2, 3] {
            let r = hz / d
            guard r >= 20, !rates.contains(r) else { continue }
            rateMenu.addItem(withTitle: d == 1 ? "\(r) Hz (this screen)" : "\(r) Hz (1/\(d) of it)")
            rateMenu.lastItem?.tag = Self.rateTag + rates.count
            rateMenu.lastItem?.state = d == 1 ? .on : .off
            rates.append(d == 1 ? 0 : r)
        }
        rateMenu.target = self
        rateMenu.action = #selector(rateChosen)
        rateMenu.toolTip = "How many frames a second the host sends at most: this screen's refresh, or half or a third of it (less load and bandwidth, still even)."

        soundMenu.bezelStyle = .rounded
        soundMenu.addItem(withTitle: "Sound")
        soundMenu.addItem(withTitle: "Sound on")
        soundMenu.lastItem?.tag = Self.soundTag
        soundMenu.addItem(withTitle: "Sound off (silent on both)")
        soundMenu.lastItem?.tag = Self.soundTag + 1
        soundMenu.menu?.addItem(.separator())
        for (i, v) in Self.volumes.enumerated() {
            soundMenu.addItem(withTitle: "Volume \(v)%")
            soundMenu.lastItem?.tag = Self.soundTag + 10 + i
        }
        soundMenu.target = self
        soundMenu.action = #selector(soundChosen)
        soundMenu.toolTip = "The other computer's sound, played here: on or off, and how loud. Where it goes while off is in Settings."

        button(gameMouse, "Game mouse", #selector(gameMouseTapped), toggle: true)
        button(stats, "Stats", #selector(statsTapped), toggle: true)
        button(testLink, "Weak Wi-Fi test", #selector(testLinkTapped), toggle: true)
        testLink.toolTip = "Test mode: what arrives goes through a pretend 15 Mbps link, to try rate control. Logged in the results."
        button(pin, "Pin", #selector(pinTapped), toggle: true)
        let disconnect = NSButton()
        button(disconnect, "Disconnect", #selector(disconnectTapped))
        status.textColor = .secondaryLabelColor
        status.font = .systemFont(ofSize: 12)
        // The status gives way first so the bar always fits the window.
        status.lineBreakMode = .byTruncatingTail
        status.setContentCompressionResistancePriority(.init(1), for: .horizontal)

        for c in [views, colour, full, keysMenu, rateMenu, soundMenu, gameMouse, stats, testLink, pin, disconnect] as [NSControl] { c.refusesFirstResponder = true }
        // What each control does, on the status line while hovered. The
        // tooltips said some of it, but only after a wait.
        let viewText: [UInt8: String] = [
            1: "Fit: the other computer's screen is made the size of this one, so nothing is scaled and text is sharpest.",
            2: "More space: a bigger desktop on the other computer, shrunk to fit here. More room, smaller text.",
            3: "Larger: a smaller desktop on the other computer, enlarged to fit here. Bigger text, less room.",
            0: "The other computer's own screen, as it is, scaled to fit here; black bars if the shapes differ.",
        ]
        let modes = self.modes
        let keysText = hostIsMac
            ? "Send shortcuts this Mac keeps for itself (Spotlight, ⌘Tab, Mission Control) to the other Mac."
            : "Send shortcuts this Mac keeps for itself (Start, Alt+Tab, Ctrl+Alt+Del) to the PC."
        descriptions = [
            (views, { i in i >= 0 && i < modes.count ? viewText[modes[i]] : nil }),
            (colour, { i in i == 0
                ? "Fast: the lowest delay. Fine coloured detail (coloured text) is a little soft."
                : "Full colour: exact colour detail, for sharp coloured text; adds a little delay and needs more bandwidth." }),
            (full, { _ in "Full screen or a window (⌃⌥⌘F)." }),
            (keysMenu, { _ in keysText }),
            (rateMenu, { _ in "How many pictures a second the other computer sends at most." }),
            (soundMenu, { _ in "The other computer's sound here: on or off, and how loud." }),
            (gameMouse, { _ in "Game mouse: when a game on the other computer hides its pointer, this mouse moves it directly, for aiming and looking around (⌃⌥⌘M)." }),
            (stats, { _ in "Show or hide the numbers: delay, frame rate, bandwidth (⌃⌥⌘S)." }),
            (testLink, { _ in "Test mode: what arrives goes through a pretend 15 Mbps link, to try rate control." }),
            (pin, { _ in "Keep this bar open." }),
            (disconnect, { _ in "End the session (⌃⌥⌘W)." }),
        ]
        // Only one view to pick (a PC host shares its own screen): no switch.
        views.isHidden = modes.count < 2
        let buttons = NSStackView(views: [views, colour, full, keysMenu, rateMenu, soundMenu, gameMouse, stats, testLink, pin, disconnect])
        buttons.orientation = .horizontal
        buttons.spacing = 8
        // The status on its own line under the buttons: the bar had grown
        // wider than the screen (m5-test16).
        let row = NSStackView(views: [buttons, status])
        row.orientation = .vertical
        row.alignment = .centerX
        row.spacing = 4
        row.edgeInsets = NSEdgeInsets(top: 6, left: 10, bottom: 6, right: 10)
        // Too narrow a window clips the bar rather than widening the view
        // (m5-test12: a wider button pushed the picture off the screen).
        row.setClippingResistancePriority(.defaultLow, for: .horizontal)
        buttons.setClippingResistancePriority(.defaultLow, for: .horizontal)
        row.translatesAutoresizingMaskIntoConstraints = false
        addSubview(row)
        NSLayoutConstraint.activate([
            row.leadingAnchor.constraint(equalTo: leadingAnchor),
            row.trailingAnchor.constraint(equalTo: trailingAnchor),
            row.topAnchor.constraint(equalTo: topAnchor),
            row.bottomAnchor.constraint(equalTo: bottomAnchor),
        ])
    }

    required init?(coder: NSCoder) { fatalError("not used") }

    override var acceptsFirstResponder: Bool { false }

    func update(mode: UInt8, fullColour: Bool, fullScreen: Bool, statsShown: Bool, pcKeys: Bool, testLinkMbps: UInt32, gameMouse game: (allowed: Bool, inUse: Bool), status text: String) {
        gameMouse.state = game.allowed ? .on : .off
        gameMouse.title = game.inUse ? "Game mouse · in use" : "Game mouse"
        if let i = modes.firstIndex(of: mode) { views.selectedSegment = i }
        colour.selectedSegment = fullColour ? 1 : 0
        full.title = fullScreen ? "Window" : "Full screen"
        stats.state = statsShown ? .on : .off
        pin.state = pinned ? .on : .off
        let testOn = testLinkMbps > 0
        testLink.state = testOn ? .on : .off
        // The colour says it's on; the title stays the same width.
        testLink.bezelColor = testOn ? .systemOrange : nil
        testLink.contentTintColor = testOn ? .white : nil
        statusText = text
        if !describing { status.stringValue = text }
    }

    // MARK: descriptions on hover

    private var describing = false

    override func updateTrackingAreas() {
        super.updateTrackingAreas()
        trackingAreas.forEach(removeTrackingArea)
        addTrackingArea(NSTrackingArea(rect: .zero, options: [.mouseEnteredAndExited, .mouseMoved, .activeAlways, .inVisibleRect],
                                       owner: self, userInfo: nil))
    }

    override func mouseEntered(with event: NSEvent) { describe(event) }
    override func mouseMoved(with event: NSEvent) { describe(event) }
    override func mouseExited(with event: NSEvent) { showDescription(nil) }

    private func describe(_ event: NSEvent) {
        var text: String?
        for (v, say) in descriptions where !v.isHidden {
            let p = v.convert(event.locationInWindow, from: nil)
            guard v.bounds.contains(p) else { continue }
            var segment = 0
            if let s = v as? NSSegmentedControl, s.segmentCount > 0 {
                segment = min(s.segmentCount - 1, max(0, Int(p.x / (s.bounds.width / CGFloat(s.segmentCount)))))
            }
            text = say(segment)
            break
        }
        showDescription(text)
    }

    private func showDescription(_ text: String?) {
        describing = text != nil
        status.stringValue = text ?? statusText
    }

    @objc private func viewChanged() {
        let i = views.selectedSegment
        if i >= 0, i < modes.count { onCommand(.view(modes[i])) }
    }
    @objc private func colourChanged() { onCommand(.colour(colour.selectedSegment == 1)) }
    @objc private func fullTapped() { onCommand(.fullScreen) }
    @objc private func statsTapped() { onCommand(.stats) }
    @objc private func gameMouseTapped() { onCommand(.gameMouse) }
    @objc private func testLinkTapped() { onCommand(.testLink) }
    @objc private func keysChosen() {
        guard let tag = keysMenu.selectedItem?.tag else { return }
        let i = tag - Self.shortcutTag
        if i >= 0, i < keySets.count { onCommand(.keys(keySets[i])) }
    }
    @objc private func rateChosen() {
        guard let tag = rateMenu.selectedItem?.tag else { return }
        let i = tag - Self.rateTag
        guard i >= 0, i < rates.count else { return }
        for item in rateMenu.itemArray where item.tag >= Self.rateTag {
            item.state = item.tag == tag ? .on : .off
        }
        onCommand(.rate(rates[i]))
    }
    /// Shows the sound's state: the button's title and the ticks.
    func setSound(on: Bool, volume: Int, offOnHost: Bool) {
        soundMenu.item(at: 0)?.title = !on ? "Sound off" : volume == 100 ? "Sound" : "Sound \u{00B7} \(volume)%"
        for item in soundMenu.itemArray where item.tag >= Self.soundTag {
            switch item.tag - Self.soundTag {
            case 0: item.state = on ? .on : .off
            case 1:
                item.state = on ? .off : .on
                item.title = offOnHost ? "Sound off here (plays on the host)" : "Sound off (silent on both)"
            case let i where i >= 10 && i - 10 < Self.volumes.count:
                item.state = on && Self.volumes[i - 10] == volume ? .on : .off
            default: break
            }
        }
    }
    @objc private func soundChosen() {
        guard let tag = soundMenu.selectedItem?.tag else { return }
        switch tag - Self.soundTag {
        case 0: onCommand(.sound(true))
        case 1: onCommand(.sound(false))
        case let i where i >= 10 && i - 10 < Self.volumes.count: onCommand(.volume(Self.volumes[i - 10]))
        default: break
        }
    }
    @objc private func pinTapped() { pinned.toggle() }
    @objc private func disconnectTapped() { onCommand(.disconnect) }
}

/// The bar's floating handle (as on the Windows viewer): a small rounded tab
/// near the top of the viewer with a chevron. A click toggles the bar; it can
/// be dragged sideways and the position is kept. Clicks on it never reach
/// the host.
final class BarHandle: NSView {
    var onClick: () -> Void = {}
    /// Dragged: the new centre, as a fraction 0...1 across the viewer.
    var onMoved: (CGFloat) -> Void = { _ in }
    /// Centre X relative to the superview's centre (set by the owner).
    var centre: NSLayoutConstraint?
    private var dragStart: (x: CGFloat, constant: CGFloat)?
    private var moved = false
    static let size = NSSize(width: 60, height: 24)
    private let chevron = NSImageView()

    private static func chevron(open: Bool) -> NSImage {
        NSImage(systemSymbolName: open ? "chevron.compact.up" : "chevron.compact.down",
                accessibilityDescription: open ? "Close Glass controls" : "Glass controls") ?? NSImage()
    }

    /// The bar is open below it: the chevron points up (a click closes it).
    func setOpen(_ open: Bool) { chevron.image = Self.chevron(open: open) }

    init() {
        super.init(frame: NSRect(origin: .zero, size: Self.size))
        wantsLayer = true
        translatesAutoresizingMaskIntoConstraints = false
        alphaValue = 0.85
        chevron.image = Self.chevron(open: false)
        chevron.symbolConfiguration = .init(pointSize: 15, weight: .semibold)
        chevron.contentTintColor = NSColor(srgbRed: 0.96, green: 0.95, blue: 0.93, alpha: 1)
        chevron.translatesAutoresizingMaskIntoConstraints = false
        addSubview(chevron)
        NSLayoutConstraint.activate([
            widthAnchor.constraint(equalToConstant: Self.size.width),
            heightAnchor.constraint(equalToConstant: Self.size.height),
            chevron.centerXAnchor.constraint(equalTo: centerXAnchor),
            chevron.centerYAnchor.constraint(equalTo: centerYAnchor),
        ])
        toolTip = "Glass controls (drag to move)"
    }

    required init?(coder: NSCoder) { fatalError("not used") }

    override var wantsUpdateLayer: Bool { true }

    override func updateLayer() {
        layer?.backgroundColor = NSColor(srgbRed: 40 / 255, green: 46 / 255, blue: 56 / 255, alpha: 1).cgColor
        layer?.borderColor = NSColor(srgbRed: 130 / 255, green: 140 / 255, blue: 150 / 255, alpha: 1).cgColor
        layer?.borderWidth = 1
        layer?.cornerRadius = Self.size.height / 2
    }

    override func updateTrackingAreas() {
        super.updateTrackingAreas()
        trackingAreas.forEach(removeTrackingArea)
        addTrackingArea(NSTrackingArea(rect: .zero, options: [.mouseEnteredAndExited, .activeAlways, .inVisibleRect],
                                       owner: self, userInfo: nil))
    }

    override func mouseEntered(with event: NSEvent) { alphaValue = 1 }
    override func mouseExited(with event: NSEvent) { if dragStart == nil { alphaValue = 0.85 } }
    override func resetCursorRects() { addCursorRect(bounds, cursor: .pointingHand) }
    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }
    override var acceptsFirstResponder: Bool { false }

    override func mouseDown(with event: NSEvent) {
        guard let sv = superview else { return }
        dragStart = (sv.convert(event.locationInWindow, from: nil).x, centre?.constant ?? 0)
        moved = false
    }

    override func mouseDragged(with event: NSEvent) {
        guard let start = dragStart, let sv = superview else { return }
        let dx = sv.convert(event.locationInWindow, from: nil).x - start.x
        if abs(dx) > 3 { moved = true }
        guard moved else { return }
        let half = max(0, (sv.bounds.width - bounds.width) / 2)
        centre?.constant = max(-half, min(half, start.constant + dx))
    }

    override func mouseUp(with event: NSEvent) {
        defer { dragStart = nil }
        guard dragStart != nil else { return }
        if moved, let sv = superview {
            let span = max(1, sv.bounds.width - bounds.width)
            onMoved(min(1, max(0, 0.5 + (centre?.constant ?? 0) / span)))
        } else {
            onClick()
        }
    }
}
