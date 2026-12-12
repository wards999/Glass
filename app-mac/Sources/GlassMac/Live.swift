import AppKit
import Carbon.HIToolbox
import CGlassCore
import Foundation
import GameController
import GlassKit
import QuartzCore

// Live viewer. Core receives and reassembles on its own threads; a decode
// thread here decodes every frame (P-frames need their predecessors) and keeps
// only the newest picture; the display link presents that picture each refresh.
// LATER(M5): core's adaptive jitter buffer + presenting just ahead of vsync.
//
// M3: mouse and keyboard go to the PC. Every key combination is forwarded
// except Glass's own ⌃⌥⌘ chords (and what macOS keeps: ⌘Tab, ⌘Space,
// Mission Control). The PC's pointer shape is drawn locally as the Mac cursor.

/// Local-clock (µs) timeline of one decoded frame.
struct FrameTiming {
    var captureLocal: UInt64 // 0 until clock sync has a sample
    var lastPacket: UInt64
    var decodeEnd: UInt64
    var inputSeq: UInt32
    /// For "worst stalls here": the frame's size, whether it's a keyframe, and
    /// its network time (µs, 0 if unknown).
    var bytes = 0
    var idr = false
    var network: UInt64 = 0
}

/// One of the longest stalls on screen (M5): when (µs into the session),
/// how much longer it was held than the host's own gap between the two
/// frames (`hostGap`, 0 if unknown), and what that frame was.
struct Moment {
    var at: UInt64
    var gap: UInt64
    var hostGap: UInt64
    var total: UInt64
    var bytes: Int
    var idr: Bool
    var network: UInt64
}

/// Latency rings for one reporting window (all µs).
final class LiveStats {
    let encode = Stats() // host: capture -> encoded
    let network = Stats() // encoded (host) -> last packet here
    let queue = Stats() // last packet -> decode start
    let decode = Stats()
    let wait = Stats() // decoded -> display-link pickup (waiting for a refresh)
    let present = Stats() // submit -> on screen (presentedTime)
    let total = Stats() // capture (host) -> on screen
    let interval = Stats() // between presents
    let input = Stats() // input sent -> first frame captured after it, on screen
    var frames = 0
    var presented = 0
    var bytes = 0
    /// Frames on screen at the refresh they were presented for (macOS put
    /// the layer straight on the display), and a refresh or more later
    /// (through the window compositor).
    var onTime = 0
    var later = 0

    func reset() {
        for s in [encode, network, queue, decode, wait, present, total, interval, input] { s.reset() }
        frames = 0
        presented = 0
        bytes = 0
        onTime = 0
        later = 0
    }
}

/// Glass's own shortcuts: ⌃⌥⌘ + key. Everything else goes to the PC.
let glassChord: NSEvent.ModifierFlags = [.control, .option, .command]

/// Whether the Mac keyboard is ISO (e.g. UK): two keys swap codes vs a PC.
func keyboardIsISO() -> Bool {
    Int(KBGetLayoutType(Int16(LMGetKbdType()))) == Int(kKeyboardISO)
}

final class LiveViewer: NSObject, NSWindowDelegate {
    let client: GlassClient
    let renderer: Renderer
    var onFinish: (String) -> Void = { _ in }
    /// ⌘ -> Win, ⌃ -> Ctrl instead of the default ⌘ -> Ctrl, ⌃ -> Win.
    var pcStyleModifiers = UserDefaults.standard.bool(forKey: "pcStyleModifiers")
    private var bar: ControlBar?
    private var handle: BarHandle?
    private var barCentre: NSLayoutConstraint?
    private var handleFrac: CGFloat = {
        let v = UserDefaults.standard.object(forKey: "barHandleFrac") as? Double
        return CGFloat(v ?? 0.5)
    }()
    private var barSeen: UInt64 = 0
    private var lastBarUpdate: UInt64 = 0
    private var seenChanges: UInt32 = 0 // main thread
    private var wantFullColour = UserDefaults.standard.bool(forKey: "fullColour")
    /// Clipboard sharing (M5c; main thread), and when it was last polled.
    private var clip: ClipboardSync?
    private var lastClipPoll: UInt64 = 0
    private var clipSummary = "off" // under `lock`

    private var window: NSWindow!
    private var view: MetalView!
    private var layer: CAMetalLayer!
    private var overlay: NSTextField!
    private var link: CADisplayLink?
    /// Each refresh, the newest decoded frame is presented a few ms before
    /// the next one ([`Self::presentLead`]): every picture is sampled at the
    /// same point, so motion moves in even steps, and it's shown sooner
    /// than when presented at the tick just after a refresh (m5-test2:
    /// 32 ms). Presenting each frame as it was decoded (m5-test3) doesn't
    /// suit the host sending twice the refresh.
    private let presentPath = "late in each refresh, the newest frame"
    /// How long before the next refresh the frame goes (s): from 3 ms (every
    /// ms here is a ms of lag), raised a ms at a time while more than 3% of
    /// a 2 s stretch missed (a miss costs a whole refresh: m5-test35, 9% late
    /// at 3 ms during a game), lowered again after a clean stretch.
    private var presentLead = 0.003
    private var leadMax = 0.003
    private var leadCheck: UInt64 = 0
    /// Presents and late ones since the last check (under `lock`).
    private var windowShown = 0
    private var windowLate = 0
    private var keyMonitor: Any?
    private var finished = false
    private let started = GlassClock.nowUs()
    /// The running log (main thread).
    private let log = SessionLog(kind: "viewer")
    /// This Mac's Wi-Fi link during the session (M4 step 5).
    private let wifi = WifiWatch()
    /// The host's sound (M4b), from when it first comes (main thread).
    private var player: AudioPlayer?
    /// The sound line, kept for the report after the client closes, and
    /// the sound's delay (core's part, and the output device's), for A/V.
    private var audioLine = ""
    /// The latest "Wi-Fi spikes" and "Wi-Fi pauses compared" lines, kept
    /// like `audioLine`: once the client is closed (the host ending the
    /// session closes it before the results are written) it gives "".
    private var spikesLine = ""
    private var pauseAbLine = ""
    private var audioLatencyMs = 0.0
    private var outputLatencyMs = 0.0
    /// The bar's Sound menu (v21), kept between sessions: on here, the
    /// volume (%), and where it goes while off (Settings).
    private var soundOn = UserDefaults.standard.object(forKey: "soundOn") as? Bool ?? true
    private var soundVolume = UserDefaults.standard.object(forKey: "soundVolume") as? Int ?? 100
    /// Silent on both when the sound is off here (no setting since 8 Dec).
    private let soundOffOnHost = false
    /// Sound against picture, once a second while both come (ms; under
    /// `lock`): the sum of sound minus picture, samples, lowest, highest,
    /// and the sum of the sound queued here.
    private var av: [Double] = [0, 0, .greatestFiniteMagnitude, -.greatestFiniteMagnitude, 0]
    /// The sound held to wait for the picture (ms), adjusted once a second.
    private var audioFloorMs = 20.0
    private var lastSync: UInt64 = 0
    /// The picture's capture -> screen p50 over the last couple of seconds
    /// (ms), from the overlay's window.
    private var picturePrevMs = 0.0

    private var windowStart = GlassClock.nowUs()
    private var lastOverlay: UInt64 = 0
    private let iso = keyboardIsISO()

    // Main thread only.
    private var cursorGeneration: UInt32 = 0
    private var cursorShape: (info: GLASS_CursorInfo, rgba: [UInt8])?
    private var keysHeldWithCommand = Set<UInt16>() // macOS drops their keyUp
    private var scrollAccum = (dy: 0.0, dx: 0.0)
    private var lastPoint: (x: UInt16, y: UInt16) = (32768, 32768)
    /// Game mouse (v22): wanted (Settings; ⌃⌥⌘M), the host's pointer is held
    /// by a game, and on now (pointer detached from the mouse, hidden).
    /// On: it only acts while a game holds the pointer (8 Dec).
    private var gameMouse = true
    private var cursorCaptured = false
    private var relative = false
    private var moveAccum = (dx: 0.0, dy: 0.0)
    /// When a mouse last gave raw movement (GameController's GCMouse;
    /// `CACurrentMediaTime`); while recent, NSEvent's movement is ignored.
    private var rawMoveAt = 0.0
    private var rawHooked = false
    /// The mouse giving raw movement now: one at a time, as one mouse can
    /// show up as more than one GCMouse (a receiver's several interfaces),
    /// which would count each movement twice.
    private var rawSource: ObjectIdentifier?
    /// Game mouse speed (Settings), × what the mouse reports.
    private let moveScale: Double = {
        let v = UserDefaults.standard.double(forKey: "gameMouseSpeed")
        return v > 0 ? v : 0.25 // the Settings default
    }()
    /// For the results: movement as the mouse reported it (raw), as macOS
    /// moved the pointer (NSEvent), and what was sent; mice seen, mice
    /// that moved, and raw movement ignored from a second mouse at once.
    private var gm = (raw: 0.0, pointer: 0.0, sent: 0.0, ignored: 0.0)
    private var gmMice = Set<ObjectIdentifier>()
    /// Times the host said a game took hold of its pointer.
    private var gmHeld = 0
    private var gmMoved = Set<ObjectIdentifier>()

    // Shared by the decode thread, presented handlers and main; guarded by `lock`.
    private let lock = NSLock()
    private var latest: (CVPixelBuffer, FrameTiming)?
    /// The longest gaps on screen, longest first (under `lock`).
    private var worst: [Moment] = []
    /// Settings -> Wi-Fi pauses for this session, for the results.
    private var pausesWord = "off"
    private var stopReason: String?
    private var superseded = 0
    /// Send timing locked to this screen (v20): the lock, `Pace` messages
    /// sent and the sum of their shifts (µs). Main thread.
    private let phaseLock = PhaseLock(screenHz: NSScreen.main?.maximumFramesPerSecond ?? 60)
    private var paceSent = 0
    private var paceTotalUs = 0
    private var pacePeriodNs: UInt32 = 0
    private var submittedCount = 0 // handed to Core Animation (presented = confirmed on screen)
    private var decodeErrors = 0
    private var usingHardware = false
    private var lastPresentedUs: UInt64 = 0
    /// The host's capture time of the last frame shown (µs, ours).
    private var lastShownCaptureUs: UInt64 = 0
    private var lastInputMeasured: UInt32 = 0
    private var finalStats = GLASS_ClientStats()
    private let session = LiveStats()
    private let recent = LiveStats() // last ~2 s, for the overlay

    /// A test session another machine started here (ADR 0038): its id (in
    /// the results, for `glass test`) and the settings it asked for, in
    /// place of this Mac's own. Set before `open`.
    struct TestSpec {
        let id: UInt32
        /// "quick", "wait" or "compare".
        let pauses: String
        let steady: Bool
        /// The moving test scene, scored here as the Windows viewer does
        /// (m5-test159; before, this viewer only showed it).
        var scorecard = false
        /// Present mode (`TEST_PRESENT_*`, m5-test165, a trial): 0 as
        /// always; 1 without waiting for the display's sync; 2 as 1, as soon
        /// as each frame is decoded; 3 (m5-test168) as soon as decoded but
        /// in step with the display (no tearing).
        var present: UInt8 = 0
        /// Ask the host to send at this Mac's refresh (m5-test171, a trial).
        var sendRefresh = false
    }
    var test: TestSpec?
    private var presentMode: UInt8 = 0
    /// Keeps this Mac's screen on while viewing (m5-test170: a test session
    /// with the screen asleep showed nothing, as a video player would).
    private var awake: NSObjectProtocol?
    /// This Mac's power draw while viewing (m5-test171).
    private let power = PowerMeter()
    /// Lowest delay (mode 2): when the last picture went, and whether the
    /// next is already waiting for its turn (main thread). At most one new
    /// picture a refresh (m5-test167: every frame as it came, ~100 a second
    /// on a 60 Hz screen, made a burst after a Wi-Fi hold look like jumps).
    private var lastQuickPresent: CFTimeInterval = 0
    private var quickWaiting = false
    /// The scorecard's scoring (a test session with `scorecard`): set up in
    /// `open`, fed by the decode loop, the present handler and `tick`.
    private var card: ScorecardRun?
    /// It gives up if the scene hasn't started by then.
    private var cardDeadline: UInt64 = 0

    init(client: GlassClient) throws {
        self.client = client
        renderer = try Renderer()
        // Mac host: ⌘ stays ⌘ (the HID GUI key), so use the PC-style mapping.
        if client.hostIsMac { pcStyleModifiers = true }
    }

    /// Last stream parameters seen (still readable after the client closes).
    private lazy var shownInfo = client.info

    private var streamDesc: String {
        let i = shownInfo
        return "\(i.width)x\(i.height) @ \(i.fps) Hz HEVC \(Int32(i.chroma) == GLASS_CHROMA_444 ? "4:4:4" : "4:2:0")"
    }

    func open() {
        if test?.scorecard == true {
            let i = client.info
            card = ScorecardRun(client: client, width: Int(i.width), height: Int(i.height), fps: Int(i.fps))
            cardDeadline = GlassClock.nowUs() + 20_000_000
        }
        // A real size even if the stream hasn't said yet (0x0 breaks AppKit).
        let w = CGFloat(max(client.info.width, 1) == 1 ? 1920 : client.info.width)
        let h = CGFloat(max(client.info.height, 1) == 1 ? 1080 : client.info.height)
        let screen = NSScreen.main
        let scale = screen?.backingScaleFactor ?? 2
        // Windowed size: 1:1 pixels if that fits, else 80% of the screen.
        var size = NSSize(width: w / scale, height: h / scale)
        if let vf = screen?.visibleFrame, size.width > vf.width * 0.9 || size.height > vf.height * 0.9 {
            let s = min(vf.width * 0.8 / size.width, vf.height * 0.8 / size.height)
            size = NSSize(width: (size.width * s).rounded(), height: (size.height * s).rounded())
        }
        window = NSWindow(contentRect: NSRect(origin: .zero, size: size),
                          styleMask: [.titled, .closable, .miniaturizable, .resizable],
                          backing: .buffered, defer: false)
        window.title = "Glass — \(client.hostName)"
        window.isReleasedWhenClosed = false
        window.collectionBehavior = [.fullScreenPrimary]
        pictureAspect = NSSize(width: w, height: h)
        window.contentAspectRatio = pictureAspect
        window.backgroundColor = .black
        window.acceptsMouseMovedEvents = true
        window.delegate = self

        view = MetalView(frame: NSRect(origin: .zero, size: size))
        view.wantsLayer = true
        layer = (view.layer as! CAMetalLayer)
        layer.device = renderer.device
        layer.pixelFormat = .bgra8Unorm
        layer.framebufferOnly = true
        // A test uses the asker's mode; otherwise Settings -> Display
        // (m5-test166, a trial: "Lowest delay" is mode 2).
        presentMode = test.map { $0.present } ?? Self.savedDisplayMode()
        if test?.sendRefresh == true { client.sendTune(UInt8(GLASS_TUNE_SEND_REFRESH), 1) }
        awake = ProcessInfo.processInfo.beginActivity(options: [.idleDisplaySleepDisabled, .userInitiated],
                                                      reason: "Viewing another computer")
        layer.displaySyncEnabled = presentMode == 0 || presentMode == 3
        // Settings -> Colour matching (a trial): the picture is sRGB (BT.709
        // primaries), so labelling it lets macOS show it as the PC does on a
        // wide-gamut (P3) screen. Unlabelled, it goes to the screen as is:
        // a little oversaturated there, but no conversion.
        if UserDefaults.standard.bool(forKey: "colourMatch") {
            layer.colorspace = CGColorSpace(name: CGColorSpace.sRGB)
        }
        // Opaque, so full screen can skip compositing.
        layer.isOpaque = true
        layer.backgroundColor = NSColor.black.cgColor
        view.onResize = { [weak self] in self?.updateDrawableSize() }
        view.onMouse = { [weak self] e in self?.handleMouse(e) }

        overlay = NSTextField(labelWithString: "Connected to \(client.hostName) (\(client.host), encrypted). Waiting for the first frame…")
        overlay.font = .monospacedSystemFont(ofSize: 12, weight: .regular)
        overlay.textColor = .white
        overlay.drawsBackground = true
        overlay.backgroundColor = NSColor.black.withAlphaComponent(0.65)
        overlay.translatesAutoresizingMaskIntoConstraints = false
        view.addSubview(overlay)
        NSLayoutConstraint.activate([
            overlay.leadingAnchor.constraint(equalTo: view.leadingAnchor, constant: 12),
            overlay.topAnchor.constraint(equalTo: view.topAnchor, constant: 12),
        ])

        let bar = ControlBar(hostIsMac: client.hostIsMac, viewsOK: Int32(client.hostCaps) & GLASS_HOST_CAP_VIEW_MODES != 0,
                             fullColourOK: Int32(client.hostCaps) & GLASS_HOST_CAP_444 != 0)
        bar.onCommand = { [weak self] c in self?.barCommand(c) }
        bar.setSound(on: soundOn, volume: soundVolume, offOnHost: soundOffOnHost)
        // The sound buffer adjusts by itself (8 Dec, ADR 0040); a test
        // session may fix it at steadiest.
        if test?.steady == true {
            client.setAudioSteady(true)
        } else {
            client.setAudioBuffer(UInt8(GLASS_BUFFER_AUTO))
        }
        // Settings -> Wi-Fi pauses: wait them out (the default since
        // m5-test113), give up quickly, or compare both.
        switch test?.pauses ?? "wait" {
        case "compare":
            client.setComparePauses()
            pausesWord = "comparing both"
        case "quick":
            pausesWord = "giving up quickly"
        default:
            client.setWaitOutPauses(true)
            pausesWord = "waiting them out"
        }
        // Off from the last session: tell the host at once (v21).
        if !soundOn { client.setSoundMode(soundMode) }
        bar.isHidden = true
        bar.translatesAutoresizingMaskIntoConstraints = false
        view.addSubview(bar)
        // Under the handle, slid in from the edges by `placeBar` (as a
        // constraint, the centre outranked the edges and squeezed the bar).
        let barCentre = bar.centerXAnchor.constraint(equalTo: view.centerXAnchor)
        barCentre.priority = .defaultHigh
        // Never required: the bar must not decide the view's size. With
        // required edges, a longer button title made the bar
        // wider than the view, and AppKit widened the full-screen view to
        // fit it, pushing the right of the picture off the screen
        // (m5-test12). Below the window's own 500, the bar gives way.
        let barLeading = bar.leadingAnchor.constraint(greaterThanOrEqualTo: view.leadingAnchor)
        let barTrailing = bar.trailingAnchor.constraint(lessThanOrEqualTo: view.trailingAnchor)
        barLeading.priority = .init(490)
        barTrailing.priority = .init(490)
        NSLayoutConstraint.activate([
            barCentre,
            barLeading,
            barTrailing,
            // Below the handle (6 down, 24 tall), which stays while it's open.
            bar.topAnchor.constraint(equalTo: view.topAnchor, constant: 6 + BarHandle.size.height + 4),
        ])
        self.bar = bar
        self.barCentre = barCentre

        let handle = BarHandle()
        view.addSubview(handle)
        let centre = handle.centerXAnchor.constraint(equalTo: view.centerXAnchor)
        handle.centre = centre
        NSLayoutConstraint.activate([centre, handle.topAnchor.constraint(equalTo: view.topAnchor, constant: 6)])
        handle.onClick = { [weak self] in
            guard let self, let bar = self.bar else { return }
            if bar.isHidden { self.showBar() } else { self.hideBar() }
        }
        handle.onMoved = { [weak self] f in
            self?.handleFrac = f
            UserDefaults.standard.set(Double(f), forKey: "barHandleFrac")
            self?.placeBar()
        }
        self.handle = handle

        window.contentView = view
        window.center()
        window.makeKeyAndOrderFront(nil)
        window.makeFirstResponder(view)
        NSApp.activate(ignoringOtherApps: true)
        updateDrawableSize()
        window.toggleFullScreen(nil) // full screen by default (SPEC §5)

        // Keys go through a local monitor: it sees ⌘ combinations (and their
        // keyUps) before the menus do.
        keyMonitor = NSEvent.addLocalMonitorForEvents(matching: [.keyDown, .keyUp, .flagsChanged]) { [weak self] e in
            guard let self else { return e }
            return self.handleKey(e)
        }

        let link = view.displayLink(target: self, selector: #selector(tick(_:)))
        link.add(to: .main, forMode: .common)
        self.link = link

        let t = Thread { self.decodeLoop() }
        t.name = "glass.decode"
        t.qualityOfService = .userInteractive
        t.start()
    }

    /// Stats are off at the start of each session (bar or ⌃⌥⌘S for them).
    private var statsHidden = true

    func toggleOverlay() {
        statsHidden.toggle()
        overlay?.isHidden = statsHidden
    }

    /// Why the PC isn't taking input right now (shown even with stats hidden).
    private func noticeText(_ code: UInt8) -> String? {
        switch Int32(code) {
        case GLASS_NOTICE_INPUT_BLOCKED_ELEVATED:
            return "⚠️ The PC is ignoring mouse and keyboard: a program running as administrator is in front. Click another window on the PC, or use “Restart as administrator” in Glass on the PC."
        case GLASS_NOTICE_INPUT_BLOCKED_SECURE_DESKTOP:
            return "⚠️ The PC is showing a UAC prompt or the lock screen, which Glass can't see or control. Answer it on the PC itself."
        case GLASS_NOTICE_SAS_NEEDS_POLICY:
            return "⚠️ The PC didn't allow Ctrl+Alt+Del from here. On the PC, as administrator, set the policy (gpedit.msc) Windows Logon Options > Disable or enable software Secure Attention Sequence to Enabled, with Services."
        default:
            return nil
        }
    }

    /// Ends the session (from the UI); the decode thread closes the client.
    func stop(_ reason: String) {
        lock.withLock { if stopReason == nil { stopReason = reason } }
        // Its copied files can't be fetched any more (the popup goes).
        DispatchQueue.main.async { [weak self] in self?.clip?.close() }
    }

    func windowWillClose(_ notification: Notification) {
        stop("viewer closed")
    }

    /// Full screen without macOS's menu bar sliding down at the top edge (it
    /// covered the control bar); the handle and bar give full screen,
    /// disconnect and the rest.
    func window(_ window: NSWindow, willUseFullScreenPresentationOptions proposedOptions: NSApplication.PresentationOptions = []) -> NSApplication.PresentationOptions {
        [.fullScreen, .hideDock, .hideMenuBar]
    }

    /// The picture's shape, kept for the window (not used in full screen).
    private var pictureAspect = NSSize(width: 16, height: 9)

    /// Full screen is the whole screen, whatever the picture's shape: no
    /// aspect ratio while there (it's restored on the way out).
    func windowWillEnterFullScreen(_ notification: Notification) {
        window.resizeIncrements = NSSize(width: 1, height: 1)
    }

    func window(_ window: NSWindow, willUseFullScreenContentSize proposedSize: NSSize) -> NSSize {
        proposedSize
    }

    func windowDidEnterFullScreen(_ notification: Notification) {
        updateDrawableSize()
    }

    /// Switching away (⌘Tab, another window): let go of everything on the PC.
    func windowDidResignKey(_ notification: Notification) {
        keysHeldWithCommand.removeAll()
        client.releaseAll()
        updateRelative()
    }

    func windowDidBecomeKey(_ notification: Notification) {
        updateRelative()
    }

    /// ⌃⌥⌘M: game mouse on/off for this session.
    func toggleGameMouse() {
        gameMouse.toggle()
        updateRelative()
        updateBar()
    }

    /// Game mouse on while wanted, a game on the host holds its pointer and
    /// this window is in front; off otherwise. Cheap: called every frame.
    private func updateRelative() {
        let want = gameMouse && cursorCaptured && window.isKeyWindow && !finished
        guard want != relative else { return }
        relative = want
        moveAccum = (0, 0)
        client.setRelative(want)
        if want {
            hookRawMice()
            // Park the pointer on the picture, so clicks land in this window.
            if let view, let w = view.window {
                let r = w.convertToScreen(view.convert(view.bounds, to: nil))
                let top = NSScreen.screens.first?.frame.maxY ?? r.maxY
                CGWarpMouseCursorPosition(CGPoint(x: r.midX, y: top - r.midY))
            }
            _ = CGAssociateMouseAndMouseCursorPosition(0)
            NSCursor.hide()
        } else {
            _ = CGAssociateMouseAndMouseCursorPosition(1)
            NSCursor.unhide()
        }
    }

    /// Game mouse movement to the host, in whole units (the rest kept).
    private func sendMove(_ x: Double, _ y: Double) {
        gm.sent += abs(x) + abs(y)
        moveAccum.dx += x * moveScale
        moveAccum.dy += y * moveScale
        let dx = moveAccum.dx.rounded(.towardZero), dy = moveAccum.dy.rounded(.towardZero)
        moveAccum.dx -= dx
        moveAccum.dy -= dy
        if dx != 0 || dy != 0 { client.moveBy(dx: Int32(dx), dy: Int32(dy)) }
    }

    /// A mouse's raw movement for the game mouse: GameController's GCMouse
    /// gives what the mouse itself reports, without macOS's acceleration and
    /// tracking speed, as a game on a PC reads its own mouse (and as the
    /// Windows viewer sends, from raw input). NSEvent's deltas have both
    /// applied: viewing a game on QUIETPC22 from the Mac, the view turned far
    /// too fast (2026-12-03). No permission needed. Trackpads keep NSEvent's.
    private func hookRawMice() {
        guard !rawHooked else { return }
        rawHooked = true
        let hook: (GCMouse) -> Void = { [weak self] m in
            let id = ObjectIdentifier(m)
            self?.gmMice.insert(id)
            m.handlerQueue = .main
            m.mouseInput?.mouseMovedHandler = { _, dx, dy in
                self?.rawMoved(id, Double(dx), Double(dy))
            }
        }
        GCMouse.mice().forEach(hook)
        _ = NotificationCenter.default.addObserver(forName: .GCMouseDidConnect, object: nil, queue: .main) { n in
            if let m = n.object as? GCMouse { hook(m) }
        }
    }

    /// GCMouse's y is up; the host's is down (as SDL does with it).
    private func rawMoved(_ id: ObjectIdentifier, _ dx: Double, _ dy: Double) {
        guard relative else { return }
        let now = CACurrentMediaTime()
        if let s = rawSource, s != id, now - rawMoveAt < 0.25 {
            gm.ignored += abs(dx) + abs(dy)
            return
        }
        rawSource = id
        gmMoved.insert(id)
        rawMoveAt = now
        gm.raw += abs(dx) + abs(dy)
        sendMove(dx, -dy)
    }

    private func updateDrawableSize() {
        guard let layer, let view else { return }
        layer.contentsScale = view.window?.backingScaleFactor ?? layer.contentsScale
        // Keep the handle at its place across the (new) width.
        handle?.centre?.constant = (handleFrac - 0.5) * max(0, view.bounds.width - BarHandle.size.width)
        placeBar()
        let px = view.convertToBacking(view.bounds).size
        if px.width >= 1, px.height >= 1, layer.drawableSize != px { layer.drawableSize = px }
        // Picture rect in view points, for the cursor area.
        let vp = viewport
        let s = Double(max(layer.contentsScale, 1)), H = Double(px.height)
        view.cursorArea = NSRect(x: vp.originX / s, y: (H - vp.originY - vp.height) / s,
                                 width: vp.width / s, height: vp.height / s)
        applyCursor()
    }

    private var viewport: MTLViewport {
        Renderer.fitViewport(src: CGSize(width: Int(client.info.width), height: Int(client.info.height)),
                             dst: layer?.drawableSize ?? .zero)
    }

    // MARK: input (main thread)

    private func handleMouse(_ e: NSEvent) {
        if relative {
            switch e.type {
            case .mouseMoved, .leftMouseDragged, .rightMouseDragged, .otherMouseDragged:
                // The pointer stays put; the movement goes to the game. A
                // mouse's own (raw) movement comes from `rawMoved`; this is
                // for a trackpad, which isn't a GCMouse.
                gm.pointer += abs(Double(e.deltaX)) + abs(Double(e.deltaY))
                if CACurrentMediaTime() - rawMoveAt > 0.25 {
                    sendMove(Double(e.deltaX), Double(e.deltaY))
                }
                return
            default:
                break
            }
        }
        let p = view.convert(e.locationInWindow, from: nil)
        let s = layer.contentsScale
        let px = CGPoint(x: p.x * s, y: (view.bounds.height - p.y) * s)
        let (x, y) = Renderer.videoPoint(px, in: viewport)
        lastPoint = (x, y)
        switch e.type {
        case .mouseMoved, .leftMouseDragged, .rightMouseDragged, .otherMouseDragged:
            client.move(x: x, y: y)
        case .leftMouseDown, .leftMouseUp:
            // ⌃-click is a right-click on a Mac; on the PC it's Win+click, so don't translate.
            client.button(.left, down: e.type == .leftMouseDown, x: x, y: y)
        case .rightMouseDown, .rightMouseUp:
            client.button(.right, down: e.type == .rightMouseDown, x: x, y: y)
        case .otherMouseDown, .otherMouseUp:
            let buttons: [Int: GlassButton] = [2: .middle, 3: .back, 4: .forward]
            if let b = buttons[e.buttonNumber] { client.button(b, down: e.type == .otherMouseDown, x: x, y: y) }
        case .scrollWheel:
            // Precise (trackpad) deltas are points; wheel deltas are lines.
            // macOS has already applied the user's "natural scrolling" choice.
            let k = e.hasPreciseScrollingDeltas ? 6.0 : 40.0
            scrollAccum.dy += Double(e.scrollingDeltaY) * k
            scrollAccum.dx -= Double(e.scrollingDeltaX) * k
            let dy = scrollAccum.dy.rounded(.towardZero), dx = scrollAccum.dx.rounded(.towardZero)
            scrollAccum.dy -= dy
            scrollAccum.dx -= dx
            if dy != 0 || dx != 0 {
                client.scroll(dy: Int16(clamping: Int(dy)), dx: Int16(clamping: Int(dx)))
            }
        default:
            break
        }
    }

    /// Returns nil when the event went to the PC.
    private func handleKey(_ e: NSEvent) -> NSEvent? {
        guard e.window === window, !finished else { return e }
        let mods = e.modifierFlags.intersection(.deviceIndependentFlagsMask)
        switch e.type {
        case .keyDown, .keyUp:
            if mods.isSuperset(of: glassChord) { return e } // Glass menu shortcut
            let hid = GlassClient.hid(forMacKey: e.keyCode, iso: iso, pcStyle: pcStyleModifiers)
            guard hid != 0 else { return nil }
            let down = e.type == .keyDown
            if down, mods.contains(.command) { keysHeldWithCommand.insert(e.keyCode) }
            if !down { keysHeldWithCommand.remove(e.keyCode) }
            client.key(hid, down: down) // repeats arrive as further keyDowns
            return nil
        case .flagsChanged:
            flagsChanged(e)
            return nil
        default:
            return e
        }
    }

    private func flagsChanged(_ e: NSEvent) {
        let raw = e.modifierFlags.rawValue
        // Device-dependent bits tell left from right (IOLLEvent.h NX_DEVICE*).
        let bits: [UInt16: UInt] = [0x3B: 0x01, 0x38: 0x02, 0x3C: 0x04, 0x37: 0x08,
                                    0x36: 0x10, 0x3A: 0x20, 0x3D: 0x40, 0x3E: 0x2000]
        let code = e.keyCode
        if code == 0x39 { // Caps Lock: one event per press; PC toggles on each press
            let hid = GlassClient.hid(forMacKey: code, iso: iso, pcStyle: pcStyleModifiers)
            client.key(hid, down: true)
            client.key(hid, down: false)
            return
        }
        guard let bit = bits[code] else { return } // fn etc.
        let down = raw & bit != 0
        let hid = GlassClient.hid(forMacKey: code, iso: iso, pcStyle: pcStyleModifiers)
        client.key(hid, down: down)
        // macOS doesn't deliver keyUp for keys released while ⌘ was held.
        if !down, code == 0x37 || code == 0x36, !e.modifierFlags.contains(.command) {
            for k in keysHeldWithCommand {
                client.key(GlassClient.hid(forMacKey: k, iso: iso, pcStyle: pcStyleModifiers), down: false)
            }
            keysHeldWithCommand.removeAll()
        }
    }

    // MARK: clipboard

    private func pollClipboard() {
        // Not in a test session: it mustn't offer what's copied on either side.
        if clip == nil, ClipboardSync.enabled, test == nil {
            client.setFileDir(ClipboardSync.fileDir(role: "viewer"))
            // Sends what's copied now too: copy, connect, paste.
            clip = ClipboardSync(sendCurrent: true, endpoint: .init(
                send: { [client] in client.sendClipboard($0) },
                takeText: { [client] in client.takeClipboard() },
                takeOffer: { [client] in client.takeOffer() },
                fetch: { [client] in client.fetch($0) },
                progress: { [client] in client.clipProgress },
                peer: client.hostName))
        }
        guard let clip else { return }
        clip.poll()
        let summary = ClipboardSync.summary(client.clipProgress, other: "host")
        lock.withLock { clipSummary = summary }
    }

    // MARK: pointer

    private func pollCursor() {
        let (info, rgba) = client.cursor(seen: cursorGeneration)
        guard info.generation != cursorGeneration else { return }
        cursorGeneration = info.generation
        if let rgba { cursorShape = (info, rgba) } else if var s = cursorShape { s.info.visible = info.visible; cursorShape = s }
        if info.captured && !cursorCaptured { gmHeld += 1 }
        cursorCaptured = info.captured
        updateRelative()
        applyCursor()
    }

    private func applyCursor() {
        guard let view, let shape = cursorShape else { return }
        guard shape.info.visible, shape.info.width > 0 else {
            view.cursor = Self.hiddenCursor
            return
        }
        // Same scale as the picture: video px -> drawable px -> view points.
        let vp = viewport
        let k = vp.width / Double(max(client.info.width, 1)) / Double(max(layer.contentsScale, 1))
        let w = Int(shape.info.width), h = Int(shape.info.height)
        guard let provider = CGDataProvider(data: Data(shape.rgba) as CFData),
              let img = CGImage(width: w, height: h, bitsPerComponent: 8, bitsPerPixel: 32, bytesPerRow: w * 4,
                                space: CGColorSpaceCreateDeviceRGB(),
                                bitmapInfo: CGBitmapInfo(rawValue: CGImageAlphaInfo.last.rawValue),
                                provider: provider, decode: nil, shouldInterpolate: true, intent: .defaultIntent)
        else { return }
        let size = NSSize(width: Double(w) * k, height: Double(h) * k)
        let hot = NSPoint(x: Double(shape.info.hot_x) * k, y: Double(shape.info.hot_y) * k)
        view.cursor = NSCursor(image: NSImage(cgImage: img, size: size), hotSpot: hot)
    }

    private static let hiddenCursor = NSCursor(image: NSImage(size: NSSize(width: 1, height: 1)), hotSpot: .zero)

    // MARK: decode thread

    private func decodeLoop() {
        var dec = HEVCDecoder(chroma444: client.is444)
        var decChanges = client.infoChanges
        var reason: String?
        while reason == nil {
            if let r = lock.withLock({ stopReason }) {
                reason = r
                break
            }
            // The host changed the stream (size, colour): a decoder to match.
            let changes = client.infoChanges
            if changes != decChanges {
                decChanges = changes
                dec = HEVCDecoder(chroma444: client.is444)
            }
            let r = client.waitFrame(timeoutMs: 100) { meta, bytes in
                let t0 = GlassClock.nowUs()
                let pb: CVPixelBuffer?
                do {
                    pb = try dec.decode(bytes)
                } catch {
                    lock.withLock { decodeErrors += 1 }
                    client.requestKeyframe()
                    return
                }
                let t1 = GlassClock.nowUs()
                let capture = client.hostToLocal(meta.capture_ts_us) ?? 0
                if let card {
                    card.frame(captureUs: capture, encodeUs: meta.encode_us, lastPacketUs: meta.last_packet_us)
                    if let pb { card.picture(captureUs: capture, pb) }
                }
                lock.withLock {
                    usingHardware = dec.usingHardware
                    for s in [session, recent] {
                        s.frames += 1
                        s.bytes += bytes.count
                        // VideoToolbox time only (as in M1); t0...t1 also covers session setup.
                        s.decode.push(UInt32(min(dec.lastDecodeSeconds * 1e6, Double(UInt32.max))))
                        s.queue.push(span(t0, meta.last_packet_us))
                        if capture > 0 {
                            s.encode.push(meta.encode_us)
                            s.network.push(span(meta.last_packet_us, capture + UInt64(meta.encode_us)))
                        }
                    }
                    guard let pb else { return }
                    if latest != nil { superseded += 1 }
                    let net = capture > 0 ? span(meta.last_packet_us, capture + UInt64(meta.encode_us)) : 0
                    latest = (pb, FrameTiming(captureLocal: capture, lastPacket: meta.last_packet_us,
                                              decodeEnd: t1, inputSeq: meta.input_seq,
                                              bytes: bytes.count, idr: meta.flags & UInt8(GLASS_FLAG_IDR) != 0,
                                              network: UInt64(net)))
                    if presentMode >= 2 {
                        DispatchQueue.main.async { [weak self] in self?.presentQuick() }
                    }
                }
            }
            if r == .disconnected {
                reason = client.hostSaidBye ? "the host ended the session" : "the connection to the host dropped"
            }
        }
        let stats = client.stats
        lock.withLock { finalStats = stats }
        client.close()
        DispatchQueue.main.async { self.completed(reason ?? "closed") }
    }

    // MARK: control bar (main thread)

    private func showBar() {
        guard let bar else { return }
        updateBar()
        bar.isHidden = false
        placeBar()
        handle?.isHidden = false
        handle?.setOpen(true)
        barSeen = GlassClock.nowUs()
    }

    private func hideBar() {
        bar?.isHidden = true
        handle?.setOpen(false)
    }

    private func tickBar() {
        guard let bar, !bar.isHidden else { return }
        let now = GlassClock.nowUs()
        if let w = window {
            let p = bar.convert(w.mouseLocationOutsideOfEventStream, from: nil)
            // The handle above it counts as the bar.
            let onHandle = handle.map { $0.bounds.insetBy(dx: -12, dy: -12).contains($0.convert(w.mouseLocationOutsideOfEventStream, from: nil)) } ?? false
            if bar.bounds.insetBy(dx: -12, dy: -12).contains(p) || onHandle || bar.pinned { barSeen = now }
        }
        if now &- barSeen > 700_000 {
            hideBar()
        } else if now &- lastBarUpdate > 500_000 {
            updateBar()
        }
    }

    private func updateBar() {
        let i = client.info
        let st = client.stats
        let status = "\(client.hostName)  ·  \(i.width)x\(i.height)  ·  \(client.is444 ? "4:4:4" : "4:2:0")  ·  round trip \(Int((Double(st.last_rtt_us) / 1000).rounded())) ms"
        lastBarUpdate = GlassClock.nowUs()
        bar?.update(mode: i.mode, fullColour: client.is444, fullScreen: window.styleMask.contains(.fullScreen),
                    statsShown: !statsHidden, pcKeys: pcStyleModifiers,
                    gameMouse: (gameMouse, relative), status: status)
        placeBar()
    }

    /// Centres the open bar under the handle, slid in just enough to stay
    /// whole inside the view. With the handle moved to a side, the centre
    /// constraint (750) outranked the edges (490, kept below the window's
    /// own size) and AppKit squeezed the bar or cut it off instead.
    private func placeBar() {
        guard let bar, !bar.isHidden, let view else { return }
        let want = handle?.centre?.constant ?? 0
        let room = max(0, (view.bounds.width - bar.fittingSize.width) / 2 - 6)
        let x = min(max(want, -room), room)
        if barCentre?.constant != x { barCentre?.constant = x }
    }

    /// Where the host's sound goes now (v21).
    private var soundMode: UInt8 {
        UInt8(soundOn ? GLASS_SOUND_MODE_VIEWER : soundOffOnHost ? GLASS_SOUND_MODE_HOST : GLASS_SOUND_MODE_OFF)
    }

    /// Puts the Sound menu's choice into effect and keeps it for next time.
    private func applySound() {
        player?.volume = soundOn ? Float(soundVolume) / 100 : 0
        client.setSoundMode(soundMode)
        UserDefaults.standard.set(soundOn, forKey: "soundOn")
        UserDefaults.standard.set(soundVolume, forKey: "soundVolume")
        bar?.setSound(on: soundOn, volume: soundVolume, offOnHost: soundOffOnHost)
    }

    private func barCommand(_ c: ControlBar.Command) {
        switch c {
        case .sound(let on):
            soundOn = on
            applySound()
        case .volume(let v):
            soundOn = true
            soundVolume = v
            applySound()
        case .view(let m):
            client.setMode(m, allow444: wantFullColour)
            UserDefaults.standard.set(Int(m), forKey: "viewMode-\(client.host)")
        case .colour(let full):
            wantFullColour = full
            UserDefaults.standard.set(full, forKey: "fullColour")
            client.setMode(client.info.mode, allow444: full)
        case .rate(let hz):
            client.setFrameCap(hz)
        case .fullScreen:
            window.toggleFullScreen(nil)
        case .stats:
            toggleOverlay()
        case .pcKeys:
            if !client.hostIsMac {
                pcStyleModifiers.toggle()
                UserDefaults.standard.set(pcStyleModifiers, forKey: "pcStyleModifiers")
            }
        case .gameMouse:
            toggleGameMouse()
        case .keys(let keys):
            client.releaseAll()
            for k in keys { client.key(k, down: true) }
            for k in keys.reversed() { client.key(k, down: false) }
        case .disconnect:
            window.performClose(nil)
        }
        updateBar()
    }

    /// The host switched view or colour: new picture shape and pointer scale.
    private func streamChanged() {
        let i = client.info
        // When the host stops, the stream drops to 0x0: never hand AppKit a
        // 0:0 aspect ratio (leaving full screen then computes a NaN frame and
        // throws: the m3d-test12/14 crashes).
        guard i.width > 0, i.height > 0, !finished else { return }
        shownInfo = i
        pictureAspect = NSSize(width: Int(i.width), height: Int(i.height))
        // Only in a window: in full screen the aspect ratio made AppKit size
        // the content 16:9 at the screen's height, wider than a 16:10 Mac
        // (m5-test11: the right ~10% of the PC's screen off the edge). Full
        // screen letterboxes instead (fitViewport).
        if !window.styleMask.contains(.fullScreen) { window.contentAspectRatio = pictureAspect }
        updateDrawableSize()
        cursorGeneration &-= 1 // rescale the pointer on the next poll
        updateBar()
    }

    // MARK: main thread

    @objc private func tick(_ link: CADisplayLink) {
        // The newest frame goes a few ms before the next refresh. Every
        // refresh schedules its own (m5-test4: when one ran late, the next
        // refresh saw it still pending and skipped: 51.5 fps shown of 60).
        let target = link.targetTimestamp
        refreshPeriod = link.targetTimestamp - link.timestamp
        adaptLead()
        let wait = target - CACurrentMediaTime() - presentLead
        if presentMode >= 2 {
            // (Lowest) low delay: pictures go as they're decoded (`presentQuick`).
        } else if wait > 0.0005 {
            DispatchQueue.main.asyncAfter(deadline: .now() + wait) { [weak self] in self?.presentNow(for: target) }
        } else {
            presentNow(for: target)
        }
        pollCursor()
        tickBar()
        tickHandle()
        let changes = client.infoChanges
        if changes != seenChanges {
            seenChanges = changes
            streamChanged()
            let i = client.info
            if i.width > 0, i.height > 0 { card?.resize(width: Int(i.width), height: Int(i.height), fps: Int(i.fps)) }
        }
        let now = GlassClock.nowUs()
        if let card, !finished {
            if card.tick(nowUs: now) {
                stop("scorecard done")
            } else if !card.started, now > cardDeadline {
                stop("the scorecard's scene didn't start (an older host?)")
            }
        }
        if now - lastClipPoll >= 150_000 {
            lastClipPoll = now
            pollClipboard()
            // The host's sound: play it once it comes.
            if player == nil, let ring = client.audioRing() {
                player = AudioPlayer(ring: ring)
                player?.volume = soundOn ? Float(soundVolume) / 100 : 0
            }
            // Not overwritten by "" from a client already closed (m5-test111
            // lost the sound line when the host ended the session).
            let a = client.audioLine, sp = client.spikesLine, ab = client.pauseAbLine
            if !a.isEmpty { audioLine = a }
            if !sp.isEmpty { spikesLine = sp }
            if !ab.isEmpty { pauseAbLine = ab }
            if let player {
                let st = client.audioStats
                audioLatencyMs = Double(st.latency_ms)
                outputLatencyMs = player.outputLatencyMs
                // A/V sync: once a second, hold the sound so it plays when
                // the picture shows (m4b-test2: sound 23 ms ahead of a slow
                // picture). Sound a little late is far less noticeable than
                // early, so aim 5 ms behind.
                if now - lastSync >= 1_000_000, audioLatencyMs > 0, picturePrevMs > 0 {
                    lastSync = now
                    let sound = audioLatencyMs + outputLatencyMs
                    if soundOn {
                        // For the results: how far the sound is behind.
                        let d = sound - picturePrevMs
                        let q = Double(st.queued_ms)
                        lock.withLock {
                            av[0] += d
                            av[1] += 1
                            av[2] = min(av[2], d)
                            av[3] = max(av[3], d)
                            av[4] += q
                        }
                    }
                    let want = Double(st.queued_ms) + (picturePrevMs + 5 - sound)
                    audioFloorMs += (min(max(want, 20), 80) - audioFloorMs) * 0.5
                    client.setAudioMinTarget(UInt64(audioFloorMs * 1_000))
                }
            }
        }
        if let a = phaseLock.advise(nowUs: now) {
            client.pace(periodNs: a.0, shiftUs: a.1)
            paceSent += 1
            paceTotalUs += Int(a.1)
            pacePeriodNs = a.0
        }
        if now - lastOverlay >= 250_000 {
            lastOverlay = now
            updateOverlay(now)
        }
        // The running log, every 10 s (a crash or a later session can't
        // lose it).
        if now - started >= SessionLog.every, log.due(now) {
            let st = client.stats
            lock.withLock { finalStats = st }
            log.write(report(SessionLog.running))
        }
    }

    /// Presents the newest decoded frame, if there's a new one (main
    /// thread).
    /// Lowest delay: the newest picture now, or once a refresh has passed
    /// since the last one (main thread).
    /// Settings -> Display: 0 Standard, 2 Lowest delay (m5-test169: Low
    /// delay, 3, was worst in a 3D game, queueing behind the refresh: a
    /// test-only mode now, and a saved 3 reads as Standard); 166-167's
    /// switch was on/off for Lowest delay.
    static func savedDisplayMode() -> UInt8 {
        if let m = UserDefaults.standard.object(forKey: "displayMode") as? Int { return m == 2 ? 2 : 0 }
        return UserDefaults.standard.bool(forKey: "lowDelayDisplay") ? 2 : 0
    }

    private func presentQuick() {
        let now = CACurrentMediaTime()
        let next = lastQuickPresent + refreshPeriod * 0.9
        if now >= next {
            lastQuickPresent = now
            presentNow(for: now)
        } else if !quickWaiting {
            quickWaiting = true
            DispatchQueue.main.asyncAfter(deadline: .now() + (next - now)) { [weak self] in
                guard let self else { return }
                self.quickWaiting = false
                self.lastQuickPresent = CACurrentMediaTime()
                self.presentNow(for: self.lastQuickPresent)
            }
        }
    }

    private func presentNow(for target: CFTimeInterval) {
        guard !finished else { return }
        let item: (CVPixelBuffer, FrameTiming)? = lock.withLock {
            defer { latest = nil }
            return latest
        }
        guard let item else { return }
        present(item.0, item.1, for: target)
    }

    /// Every 2 s: more margin if presents missed, less after a clean stretch.
    private func adaptLead() {
        let now = GlassClock.nowUs()
        guard now - leadCheck >= 2_000_000 else { return }
        leadCheck = now
        let (shown, late) = lock.withLock { () -> (Int, Int) in
            defer { windowShown = 0; windowLate = 0 }
            return (windowShown, windowLate)
        }
        guard shown >= 30 else { return }
        if late * 100 > shown * 3 {
            presentLead = min(presentLead + 0.001, 0.008)
        } else if late == 0 {
            presentLead = max(presentLead - 0.0005, 0.003)
        }
        leadMax = max(leadMax, presentLead)
    }

    /// The display's refresh interval (s), from the display link.
    private var refreshPeriod: CFTimeInterval = 1.0 / 60

    /// The bar's handle shows only while the pointer is near the top (or
    /// the bar is open), and for the first seconds: anything drawn over the
    /// picture makes macOS composite the window, a refresh later (M5).
    private var handleSeenUs: UInt64 = 0

    private func tickHandle() {
        guard let handle, let bar, bar.isHidden, let w = window else { return }
        let now = GlassClock.nowUs()
        let p = view.convert(w.mouseLocationOutsideOfEventStream, from: nil)
        let nearTop = view.bounds.contains(p) && p.y > view.bounds.height - 64
        if nearTop || now - started < 5_000_000 { handleSeenUs = now }
        let show = now - handleSeenUs < 1_500_000
        if handle.isHidden == show { handle.isHidden = !show }
    }

    @discardableResult
    private func present(_ pb: CVPixelBuffer, _ t: FrameTiming, for target: CFTimeInterval) -> Bool {
        guard let drawable = layer.nextDrawable(), let cb = renderer.queue.makeCommandBuffer() else { return false }
        renderer.encode(pb, to: drawable.texture, in: cb, fit: true)
        let submitted = GlassClock.nowUs()
        lock.withLock { submittedCount += 1 }
        // This is the refresh's present deadline (a few ms before it): how
        // long the frame had been ready by then, for the timing lock.
        if t.decodeEnd > 0 { phaseLock.landed(readyUs: t.decodeEnd, deadlineUs: submitted) }
        let client = self.client
        // On time: shown one refresh after the deadline it was presented
        // for, which is macOS's own pipeline even straight to the display
        // (m5-test16: the Metal overlay said Direct while every frame
        // showed then). Later: it missed (the lead too short) or the
        // compositor took it.
        let onTimeBy = target + refreshPeriod * 1.5
        drawable.addPresentedHandler { [weak self] d in
            guard let self, d.presentedTime > 0 else { return }
            let shown = GlassClock.us(fromMediaTime: d.presentedTime)
            let onTime = d.presentedTime < onTimeBy
            if t.captureLocal > 0 {
                self.card?.presented(captureUs: t.captureLocal, shownUs: shown, inputSeq: t.inputSeq)
            }
            // First frame showing a newer input: input -> screen.
            let sentAt = t.inputSeq != 0 ? client.inputSentUs(t.inputSeq) : nil
            self.lock.withLock {
                let newInput = t.inputSeq != self.lastInputMeasured && sentAt != nil
                if newInput { self.lastInputMeasured = t.inputSeq }
                self.windowShown += 1
                if !onTime { self.windowLate += 1 }
                for s in [self.session, self.recent] {
                    s.presented += 1
                    if onTime { s.onTime += 1 } else { s.later += 1 }
                    s.wait.push(span(submitted, t.decodeEnd))
                    s.present.push(span(shown, submitted))
                    if t.captureLocal > 0 { s.total.push(span(shown, t.captureLocal)) }
                    if self.lastPresentedUs > 0 { s.interval.push(span(shown, self.lastPresentedUs)) }
                    if newInput, let sentAt { s.input.push(span(shown, sentAt)) }
                }
                // The longest stalls on screen, after the first 2 s (start-up):
                // how much longer than the host's own gap between the two
                // frames. A screen that changed only every 100 ms (or stood
                // still) is shown 100 ms apart by design, not a stall
                // (7 Dec: every "worst moment" was a 100 ms gap with the
                // PC's frames as far apart).
                let captureGap = t.captureLocal > 0 && self.lastShownCaptureUs > 0
                    ? t.captureLocal &- self.lastShownCaptureUs : 0
                if t.captureLocal > 0 { self.lastShownCaptureUs = t.captureLocal }
                let gapUs = self.lastPresentedUs > 0 ? shown &- self.lastPresentedUs : 0
                let added = captureGap > 0 ? (gapUs > captureGap ? gapUs - captureGap : 0) : gapUs
                if self.lastPresentedUs > 0, shown > self.started + 2_000_000, added > 20_000 {
                    let gap = added
                    if self.worst.count < 6 || gap > (self.worst.last?.gap ?? 0) {
                        self.worst.append(Moment(at: shown - self.started, gap: gap, hostGap: captureGap,
                                                 total: t.captureLocal > 0 ? shown &- t.captureLocal : 0,
                                                 bytes: t.bytes, idr: t.idr, network: t.network))
                        self.worst.sort { $0.gap > $1.gap }
                        if self.worst.count > 6 { self.worst.removeLast() }
                    }
                }
                self.lastPresentedUs = shown
            }
        }
        cb.present(drawable)
        cb.commit()
        return true
    }

    private func updateOverlay(_ now: UInt64) {
        let st = client.stats
        let files = clip == nil ? nil : ClipboardSync.progressLine(client.clipProgress, peer: client.hostName)
        let text: String = lock.withLock {
            let secs = max(Double(now - windowStart) / 1e6, 0.001)
            let r = recent
            func p50(_ s: Stats) -> String { s.summary.count > 0 ? String(format: "%.1f", Double(s.summary.p50_us) / 1e3) : "-" }
            let total = r.total.summary
            if total.count > 30 { picturePrevMs = Double(total.p50_us) / 1e3 }
            let totalLine = total.count > 0
                ? String(format: "capture → screen  p50 %.1f  p99 %.1f ms", Double(total.p50_us) / 1e3, Double(total.p99_us) / 1e3)
                : (st.clock_valid ? "capture → screen  (waiting for frames)" : "capture → screen  (syncing clocks…)")
            let inp = r.input.summary
            let inputLine = inp.count > 0
                ? String(format: "input → screen    p50 %.1f  p99 %.1f ms", Double(inp.p50_us) / 1e3, Double(inp.p99_us) / 1e3)
                : "input → screen    (move or type to measure)"
            var lines = [
                "Glass  \(client.hostName) \(client.host)  \(streamDesc)  up to \(shownInfo.fps) Hz  [\(pcStyleModifiers ? "⌘→Win ⌃→Ctrl" : "⌘→Ctrl ⌃→Win")]",
                String(format: "shown %.0f fps  received %.0f fps  %.1f Mbps  on time %ld%%", Double(r.presented) / secs, Double(r.frames) / secs, Double(r.bytes) * 8 / secs / 1e6, r.onTime * 100 / max(r.onTime + r.later, 1)),
                totalLine,
                inputLine,
                "  encode \(p50(r.encode)) | network \(p50(r.network)) | queue \(p50(r.queue)) | decode \(p50(r.decode)) | wait \(p50(r.wait)) | present \(p50(r.present))   (p50 ms)",
                "lost \(st.rx.frames_lost)  skipped \(st.rx.frames_skipped)  keyframe req \(st.keyframe_requests)  decode err \(decodeErrors)  RTT \(String(format: "%.1f", Double(st.last_rtt_us) / 1e3)) ms  input events \(st.input_events)",
                "⌃⌥⌘F full screen · ⌃⌥⌘S hide stats · ⌃⌥⌘W disconnect · ⌃⌥⌘Q quit",
            ]
            if audioLatencyMs > 0 {
                lines.insert(String(format: "sound   %.0f ms + the output's %.0f ms (picture p50 %.0f ms)",
                                    audioLatencyMs, outputLatencyMs, Double(total.p50_us) / 1e3), at: 4)
            }
            if let n = noticeText(st.host_notice) { lines.insert(n, at: 0) }
            if let f = files { lines.insert(f, at: 0) }
            if now - windowStart >= 2_000_000 {
                recent.reset()
                windowStart = now
            }
            return lines.joined(separator: "\n")
        }
        overlay.stringValue = text
        // A blocking notice and files on their way show even when the stats
        // are hidden.
        let notice = noticeText(st.host_notice) ?? files
        if statsHidden {
            overlay.isHidden = notice == nil
            if let notice { overlay.stringValue = notice }
        }
        if noticeText(st.host_notice) != nil { noticesSeen.insert(st.host_notice) }
    }

    private var noticesSeen = Set<UInt8>()

    private func completed(_ reason: String) {
        guard !finished else { return }
        finished = true
        power.stop()
        if let awake { ProcessInfo.processInfo.endActivity(awake) }
        awake = nil
        updateRelative() // give the pointer back
        player?.stop()
        player = nil
        if let m = keyMonitor { NSEvent.removeMonitor(m) }
        keyMonitor = nil
        link?.invalidate()
        link = nil
        closingReason = reason
        // Free resizing from here on (clears the aspect ratio), so leaving
        // full screen can always work out a window size.
        window.resizeIncrements = NSSize(width: 1, height: 1)
        // In full screen, leave it first and close once macOS has finished
        // (windowDidExitFullScreen). Showing the results (a modal alert)
        // during the exit animation made AppKit throw: m3d-test12 crash when
        // the host stopped sharing.
        if window.styleMask.contains(.fullScreen) {
            window.toggleFullScreen(nil)
            // In case the notification never comes.
            DispatchQueue.main.asyncAfter(deadline: .now() + 3) { self.finishClose() }
        } else {
            finishClose()
        }
    }

    private var closingReason: String?

    func windowDidExitFullScreen(_ notification: Notification) {
        if finished { finishClose(); return }
        if pictureAspect.width > 0, pictureAspect.height > 0 { window.contentAspectRatio = pictureAspect }
        updateDrawableSize()
    }

    /// Closes the window (once) and hands over the report, after the close
    /// has settled.
    private func finishClose() {
        guard let reason = closingReason else { return }
        closingReason = nil
        window.delegate = nil
        // Keep the window alive until macOS is done with it.
        let w: NSWindow = window
        LiveViewer.closing.append(w)
        if w.isVisible { w.close() }
        DispatchQueue.main.asyncAfter(deadline: .now() + 5) {
            LiveViewer.closing.removeAll { $0 === w }
        }
        let text = report(reason)
        log.write(text)
        DispatchQueue.main.async { self.onFinish(text) }
    }

    /// Windows of finished viewers, kept for a few seconds (see `completed`).
    private static var closing: [NSWindow] = []

    private func report(_ reason: String) -> String {
        lock.withLock {
            let secs = max(Double(GlassClock.nowUs() - started) / 1e6, 0.001)
            let st = finalStats
            let s = session
            var out = [banner, systemInfo()]
            out.append("Live: \(client.hostName) \(client.host):\(client.port) (paired, encrypted)  \(streamDesc), \(String(format: "%.1f", secs)) s (\(reason == SessionLog.running ? reason : "ended: \(reason)"))")
            // Which Display mode this session used (m5-test169: game
            // sessions couldn't be told apart).
            out.append("  display mode: " + ["Standard", "no sync (test)", "Lowest delay", "Low delay (test)"][Int(min(presentMode, 3))])
            out.append(power.summary())
            if let t = test {
                out.append("  test \(t.id): started from another machine (ADR 0038)\(t.present > 0 ? ", present mode \(t.present)" : "")")
            }
            out.append(String(format: "  received %ld frames (%.1f fps), submitted %ld, presented %ld (%.1f fps), superseded %ld, decode errors %ld",
                              s.frames, Double(s.frames) / secs, submittedCount, s.presented, Double(s.presented) / secs, superseded, decodeErrors))
            if paceSent > 0 {
                out.append(String(format: "  send timing: locked to this screen (%.3f Hz; %ld adjustments, %+.1f ms in all)",
                                  1e9 / Double(max(pacePeriodNs, 1)), paceSent, Double(paceTotalUs) / 1000))
            }
            out.append(String(format: "  FEC (M4): rebuilt %llu lost packets in %llu frames | NACK: %llu asks, %llu packets resent, %llu frames saved, %llu completed after an ask | Wi-Fi pauses waited out: %llu (%@) | packet loss seen %.2f%% | hitches after a loss: %llu (avg %.0f ms, max %.0f ms)",
                              st.rx.recovered, st.rx.frames_recovered,
                              st.rx.nacks, st.rx.resent, st.rx.frames_nacked,
                              st.rx.asked_completed, st.rx.pause_waits,
                              pausesWord,
                              Double(st.rx.data_missing) * 100 / Double(max(st.rx.data_expected, 1)),
                              st.rx.recoveries,
                              Double(st.rx.recovery_us_total) / Double(max(st.rx.recoveries, 1)) / 1e3,
                              Double(st.rx.recovery_us_max) / 1e3))
            if !pauseAbLine.isEmpty { out.append("  " + pauseAbLine) }
            out.append("  network (M4): input marked for Wi-Fi priority: \(st.qos == 1 ? "yes" : st.qos == 2 ? "no" : "not yet") | keep-awakes sent \(st.keepalives)")
            if !spikesLine.isEmpty { out.append("  " + spikesLine) }
            if !audioLine.isEmpty {
                out.append("  " + audioLine)
                // Sound against picture: both from capture on the host.
                let picture = Double(s.total.summary.p50_us) / 1e3
                if audioLatencyMs > 0, picture > 0 {
                    let sound = audioLatencyMs + outputLatencyMs
                    let d = sound - picture
                    out.append(String(format: "  A/V (M4b): sound %.0f ms %@ the picture (sound %.0f ms incl. the output's %.0f; picture %.0f ms)",
                                      abs(d), d >= 0 ? "behind" : "ahead of", sound, outputLatencyMs, picture))
                }
            }
            // Over the session (v21), as the Windows viewer says it.
            if av[1] > 0 {
                let d = av[0] / av[1]
                out.append(String(format: "  A/V (M4b): sound %.0f ms %@ the picture on average (%+.0f to %+.0f ms over %.0f s) | sound queued here %.0f ms on average",
                                  abs(d), d >= 0 ? "behind" : "ahead of", av[2], av[3], av[1], av[4] / av[1]))
            }
            out.append("  sound here (v21): " + (soundOn ? "on, volume \(soundVolume)%" : soundOffOnHost ? "off here, played on the host" : "off (silent on both)"))
            out.append("  " + wifi.line())
            out.append(String(format: "  rate control (M5): %@ | backed off %u times%@",
                              st.video_limit_bps == 0 ? "no limit now" : String(format: "limit %.1f Mbps now", Double(st.video_limit_bps) / 1e6),
                              st.video_backoffs,
                              st.video_lowest_bps > 0 ? String(format: ", lowest %.1f Mbps", Double(st.video_lowest_bps) / 1e6) : ""))
            if !worst.isEmpty {
                // m5-test4: "the first change still felt off". Totals can't say
                // when or why; these can.
                let items = worst.map { m -> String in
                    let secs = Double(m.at) / 1e6
                    let when = String(format: "%d:%04.1f", Int(secs) / 60, secs.truncatingRemainder(dividingBy: 60))
                    var why = String(format: "%.0f KB%@", Double(m.bytes) / 1e3, m.idr ? " keyframe" : "")
                    if m.network > 0 { why += String(format: ", network %.0f ms", Double(m.network) / 1e3) }
                    if m.total > 0 { why += String(format: ", capture → screen %.0f ms", Double(m.total) / 1e3) }
                    let host = m.hostGap > 0 ? String(format: " (the host's frames %.0f ms apart)", Double(m.hostGap) / 1e3) : ""
                    return String(format: "%@ held %.0f ms longer than the host%@ (%@)", when, Double(m.gap) / 1e3, host, why)
                }
                out.append("  worst stalls here (M5): " + items.joined(separator: " | "))
            }
            out.append("  packets \(st.rx.packets) | lost frames \(st.rx.frames_lost) | skipped \(st.rx.frames_skipped) | late \(st.rx.late) | dup \(st.rx.duplicates) | bad \(st.rx.bad) | rejected \(st.crypto_bad + st.crypto_replayed) | queue full \(st.queue_full) | keyframe requests \(st.keyframe_requests)")
            out.append(String(format: "  bitrate %.1f Mbps avg | clock sync %@ (best RTT %.2f ms, last %.2f ms)",
                              Double(s.bytes) * 8 / secs / 1e6, st.clock_valid ? "ok" : "NOT SYNCED",
                              Double(st.clock_rtt_us) / 1e3, Double(st.last_rtt_us) / 1e3))
            out.append("  input: \(st.input_events) events in \(st.input_packets) packets | keyboard \(iso ? "ISO" : "ANSI"), \(pcStyleModifiers ? "PC-style (⌘→Win)" : "Mac-style (⌘→Ctrl)")")
            if gameMouse || gm.pointer + gm.raw > 0 {
                out.append(String(format: "  game mouse: %@ | the host said a game held its pointer %d times | speed %.2f× | moved %.0f as the mouse reported (raw), %.0f as macOS moved the pointer (%.2f×) | sent %.0f before the speed | mice: %d seen, %d moved, %.0f ignored from a second one at once",
                                  gameMouse ? "on" : "off", gmHeld, moveScale, gm.raw, gm.pointer, gm.raw > 0 ? gm.pointer / gm.raw : 0, gm.sent,
                                  gmMice.count, gmMoved.count, gm.ignored))
            }
            if !noticesSeen.isEmpty {
                out.append("  PC notices: \(noticesSeen.sorted().map { $0 == UInt8(GLASS_NOTICE_INPUT_BLOCKED_ELEVATED) ? "input blocked by an admin window" : "UAC prompt / lock screen" }.joined(separator: ", "))")
            }
            let shownAll = max(s.onTime + s.later, 1)
            out.append("  decoder: \(usingHardware ? "hardware" : "SOFTWARE") | presented by: \(presentPath) | on time \(s.onTime * 100 / shownAll)% (one refresh after its deadline, macOS's own pipeline), late \(s.later * 100 / shownAll)% (missed the deadline, or composited) | lead \(String(format: "%.1f", presentLead * 1000)) ms (up to \(String(format: "%.1f", leadMax * 1000)) ms: raised while presents missed)")
            out.append("  clipboard: \(clipSummary)")
            out.append(s.encode.line("encode (host)"))
            out.append(s.network.line("network"))
            out.append(s.queue.line("queue"))
            out.append(s.decode.line("decode"))
            out.append(s.wait.line("wait for refresh"))
            out.append(s.present.line("present"))
            out.append(s.total.line("capture -> screen"))
            out.append(s.input.line("input -> screen"))
            out.append(s.interval.line("present interval"))
            if let card {
                let what = "HEVC \(Int32(shownInfo.chroma) == GLASS_CHROMA_444 ? "4:4:4" : "4:2:0") from \(client.hostName)"
                out.append(card.report(what).trimmingCharacters(in: .newlines))
            }
            return out.joined(separator: "\n")
        }
    }
}
