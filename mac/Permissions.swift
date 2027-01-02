import Foundation

// The listener and its one-second timer share this result. An input arriving
// before a delayed timer must check for itself once the grant expires.
struct InputPermissions {
    private var expires: ContinuousClock.Instant?

    mutating func allowed(refresh: Bool = false, now: ContinuousClock.Instant = .now, probe: () -> Bool) -> Bool {
        if !refresh, let expires, now < expires { return true }
        let ok = probe()
        expires = ok ? now + .seconds(1) : nil
        return ok
    }
}

struct RestartWait {
    enum Action { case wait, restart, cancel }
    private var deadline: ContinuousClock.Instant?
    private var clearSince: ContinuousClock.Instant?

    mutating func next(dialog: Bool, now: ContinuousClock.Instant = .now) -> Action {
        if deadline == nil { deadline = now + .seconds(120) }
        if let deadline, now >= deadline { return .cancel }
        // Allow the sheet to appear after the grant, and Quit & Reopen to
        // terminate this process after dismissal. Only Later leaves us here.
        if dialog { clearSince = nil }
        else if let clearSince, now >= clearSince + .seconds(2) { return .restart }
        else if clearSince == nil { clearSince = now }
        return .wait
    }
}

enum PermissionStep: String {
    case input = "Accessibility"
    case screen = "ScreenCapture"

    static func next(input: Bool, screen: Bool) -> PermissionStep? {
        if !input { return .input }
        return screen ? nil : .screen
    }

    // Only a short handoff to this same copy of Lumen. Never persist Hosting until
    // the replacement process has checked both grants for itself.
    private static var handoff: String { "ResumeHosting:" + Bundle.main.bundlePath }

    static func prepareRestart(_ defaults: UserDefaults, now: Date = Date()) {
        defaults.set(now, forKey: handoff)
    }

    static func cancelRestart(_ defaults: UserDefaults) {
        defaults.removeObject(forKey: handoff)
    }

    static func takeRestart(_ defaults: UserDefaults, quiet: Bool, now: Date = Date()) -> Bool {
        guard let date = defaults.object(forKey: handoff) as? Date else { return false }
        cancelRestart(defaults)
        return !quiet && (0..<20).contains(now.timeIntervalSince(date))
    }

    // AppKit coordinates, including the title bar. Use a shorter, horizontal
    // layout below Settings when neither side has room for the vertical card.
    static func frame(by pane: CGRect, in screen: CGRect) -> CGRect? {
        let gap: CGFloat = 12, width: CGFloat = 184, height: CGFloat = 222
        let y = min(max(pane.midY - height / 2, screen.minY), screen.maxY - height)
        for x in [pane.minX - width - gap, pane.maxX + gap] {
            let rect = CGRect(x: x, y: y, width: width, height: height)
            if screen.contains(rect.integral) { return rect.integral }
        }
        let w: CGFloat = 418, h: CGFloat = 58
        let x = min(max(pane.midX - w / 2, screen.minX), screen.maxX - w)
        for y in [pane.minY - h - gap, pane.maxY + gap] {
            let rect = CGRect(x: x, y: y, width: w, height: h).integral
            if screen.contains(rect) { return rect }
        }
        // A maximized Settings window can leave no space. Never cover its UI.
        return nil
    }
}

// Screen Recording may stay denied in the current process until it exits.
// A child of this same bundle performs just the silent preflight.
@MainActor final class ScreenProbe {
    private var running: Process?

    func check(_ granted: @escaping @MainActor () -> Void) throws {
        guard running == nil else { return }
        let child = Process()
        child.executableURL = Bundle.main.executableURL
        child.arguments = ["--preflight-screen"]
        child.terminationHandler = { [weak self] task in
            DispatchQueue.main.async { [weak self] in
                guard let self, self.running === task else { return }
                self.running = nil
                if task.terminationReason == .exit && task.terminationStatus == 0 { granted() }
            }
        }
        try child.run()
        running = child
    }

    func cancel() {
        if let running, running.isRunning { running.terminate() }
        running = nil
    }
}

#if os(macOS)
import AppKit
import ApplicationServices

private final class BundleIcon: NSImageView, NSDraggingSource {
    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }
    override func shouldDelayWindowOrdering(for event: NSEvent) -> Bool { true }

    override func mouseDown(with event: NSEvent) {
        NSApp.preventWindowOrdering()
        let item = NSDraggingItem(pasteboardWriter: Bundle.main.bundleURL as NSURL)
        item.setDraggingFrame(bounds, contents: image)
        beginDraggingSession(with: [item], event: event, source: self)
    }

    func draggingSession(_ session: NSDraggingSession, sourceOperationMaskFor context: NSDraggingContext) -> NSDragOperation {
        .copy
    }
}

@MainActor final class PermissionCard: NSPanel {
    override var canBecomeKey: Bool { false }
    override var canBecomeMain: Bool { false }
    private var timer: Timer?
    private let probe = ScreenProbe()
    private var nextCheck = Date.distantPast
    private var screenGranted = CGPreflightScreenCaptureAccess()
    private var restartWait = RestartWait()
    private var paneNumber: Int?
    private var lastSeen = Date()
    private(set) var step: PermissionStep?
    var missing: Int { (AXIsProcessTrusted() ? 0 : 1) + (screenGranted ? 0 : 1) }
    private let finished: (Bool) -> Void, again: Bool

    /// [again]: this Mac had both before. macOS may still list an earlier build then, which only looks as if it were allowed.
    init(again: Bool = false, finished: @escaping (Bool) -> Void) {
        (self.finished, self.again) = (finished, again)
        super.init(contentRect: .zero, styleMask: [.titled, .closable, .nonactivatingPanel, .fullSizeContentView],
                   backing: .buffered, defer: false)
        title = "Lumen"
        titlebarAppearsTransparent = true
        // They can never be used here and would lie over the steps in the wide form.
        for unused in [NSWindow.ButtonType.miniaturizeButton, .zoomButton] { standardWindowButton(unused)?.isHidden = true }
        hidesOnDeactivate = false
        isReleasedWhenClosed = false
        isRestorable = false
        isFloatingPanel = false
        isMovable = false
        level = .normal
    }

    func start() {
        timer = Timer(timeInterval: 0.25, target: self, selector: #selector(check), userInfo: nil, repeats: true)
        RunLoop.main.add(timer!, forMode: .common)
        check()
    }

    override func close() {
        let cancelled = timer != nil
        stop()
        super.close()
        if cancelled { finished(false) }
    }

    func stop() {
        timer?.invalidate()
        timer = nil
        probe.cancel()
        orderOut(nil)
    }

    @objc private func check() {
        guard timer != nil else { return }
        guard let next = PermissionStep.next(input: AXIsProcessTrusted(), screen: screenGranted) else {
            if step == .screen {
                if isVisible { orderOut(nil) }
                switch restartWait.next(dialog: restartDialogVisible()) {
                case .wait: return
                case .cancel: close(); return
                case .restart: break
                }
            }
            stop()
            finished(true)
            return
        }
        if step != next {
            restartWait = RestartWait()
            step = next
            paneNumber = nil
            lastSeen = Date()
            let url = URL(string: "x-apple.systempreferences:com.apple.preference.security?Privacy_" + next.rawValue)!
            guard NSWorkspace.shared.open(url) else { close(); return }
        }
        if !place() {
            if isVisible { orderOut(nil) }
            if Date().timeIntervalSince(lastSeen) > 10 { close(); return }
        }
        guard next == .screen, Date() >= nextCheck else { return }
        nextCheck = Date() + 1
        do {
            try probe.check { [weak self] in
                self?.screenGranted = true
                self?.check()
            }
        } catch { close() }
    }

    // Use window metadata only. No localized button names, titles or pixels.
    private func restartDialogVisible() -> Bool {
        guard let windows = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID)
                as? [[String: Any]] else { return true }
        let settings = NSRunningApplication.runningApplications(withBundleIdentifier: "com.apple.systempreferences").first
        var panes = 0
        for info in windows {
            if let owner = info[kCGWindowOwnerName as String] as? String,
               ["UserNotificationCenter", "UserNotificationCenterAgent", "SecurityAgent", "CoreServicesUIAgent"].contains(owner) {
                return true
            }
            guard let settings, info[kCGWindowOwnerPID as String] as? pid_t == settings.processIdentifier,
                  let layer = info[kCGWindowLayer as String] as? Int else { continue }
            if layer == NSWindow.Level.modalPanel.rawValue { return true }
            if layer == 0 { panes += 1 }
        }
        return panes > 1
    }

    // Window bounds and IDs only. Keep Settings and its sheets above us, even
    // when the user moves Settings or changes the display arrangement.
    private func place() -> Bool {
        guard let top = NSScreen.screens.first?.frame.maxY,
              let settings = NSRunningApplication.runningApplications(withBundleIdentifier: "com.apple.systempreferences").first,
              let windows = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID)
                as? [[String: Any]] else { return false }
        let panes = windows.compactMap { info -> (Int, CGRect)? in
            guard info[kCGWindowOwnerPID as String] as? pid_t == settings.processIdentifier,
                  info[kCGWindowLayer as String] as? Int == 0,
                  let number = info[kCGWindowNumber as String] as? Int,
                  let bounds = info[kCGWindowBounds as String] as? NSDictionary,
                  var rect = CGRect(dictionaryRepresentation: bounds as CFDictionary) else { return nil }
            rect.origin.y = top - rect.maxY
            return (number, rect)
        }
        guard let (number, pane) = panes.max(by: { $0.1.width * $0.1.height < $1.1.width * $1.1.height }),
              let screen = NSScreen.screens.first(where: { $0.frame.contains(CGPoint(x: pane.midX, y: pane.midY)) })
                ?? NSScreen.main else { return false }
        lastSeen = Date()
        guard let target = PermissionStep.frame(by: pane, in: screen.visibleFrame) else { return false }
        let redraw = paneNumber != number || frame.size != target.size
        if frame != target { setFrame(target, display: true) }
        if redraw { drawGuide(target.size) }
        if !isVisible || redraw { order(.below, relativeTo: number) }
        paneNumber = number
        return true
    }

    private func drawGuide(_ size: CGSize) {
        let content = NSView(frame: NSRect(origin: .zero, size: size))
        contentView = content
        let compact = size.height < 150
        titleVisibility = compact ? .hidden : .visible
        if !compact {
            let line = NSBox(frame: NSRect(x: 10, y: size.height - 32, width: size.width - 20, height: 1))
            line.boxType = .separator
            content.addSubview(line)
        }
        func label(_ title: String, _ font: NSFont, _ color: NSColor, _ rect: NSRect, center: Bool = false) {
            let text = NSTextField(labelWithString: title)
            text.font = font
            text.textColor = color
            text.frame = rect
            if center { text.alignment = .center }
            content.addSubview(text)
        }
        for (i, name) in ["Mouse & keyboard", "Screen & sound"].enumerated() {
            let done = i == 0 ? step == .screen : screenGranted
            let active = i == 0 ? step == .input : step == .screen
            let x: CGFloat = compact ? 42 : 14
            let y = size.height - (compact ? 26 : 62) - CGFloat(i) * 24
            let badge = NSTextField(labelWithString: done ? "✓" : String(i + 1))
            badge.frame = NSRect(x: x, y: y, width: 18, height: 18)
            badge.font = .systemFont(ofSize: 12, weight: .semibold)
            badge.alignment = .center
            badge.textColor = active || done ? .white : .secondaryLabelColor
            badge.wantsLayer = true
            badge.layer?.cornerRadius = 9
            badge.layer?.backgroundColor = (done ? NSColor.systemGreen : active ? .controlAccentColor : .quaternaryLabelColor).cgColor
            content.addSubview(badge)
            label(name, .systemFont(ofSize: 13, weight: active ? .semibold : .regular),
                  done ? .systemGreen : active ? .labelColor : .secondaryLabelColor,
                  NSRect(x: x + 25, y: y, width: 139, height: 18))
        }
        let iconFrame = compact ? NSRect(x: 211, y: 5, width: 48, height: 48)
                                : NSRect(x: 63, y: 56, width: 58, height: 58)
        let icon = BundleIcon(frame: iconFrame)
        icon.image = NSApp.applicationIconImage
        icon.imageScaling = .scaleProportionallyUpOrDown
        icon.setAccessibilityLabel("Drag Lumen to the list")
        content.addSubview(icon)
        let x: CGFloat = compact ? 259 : 0, y: CGFloat = 11
        label("Drag to the list", .systemFont(ofSize: 13, weight: .semibold), .labelColor,
              NSRect(x: x, y: y + 17, width: size.width - x, height: 18), center: true)
        label(again ? "Already on? Remove it first" : "or turn Lumen on", .systemFont(ofSize: again ? 11 : 12), .secondaryLabelColor,
              NSRect(x: x, y: y, width: size.width - x, height: 17), center: true)
    }
}
#endif
