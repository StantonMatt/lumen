import AppKit
import ApplicationServices
import CoreServices
import IOKit.ps
import IOKit.pwr_mgt
import Network
import ScreenCaptureKit
import ServiceManagement

@MainActor final class Hosting: NSObject {
    private(set) var capture: Capture? { didSet { app.placeBehind() } }
    unowned let app: App
    private(set) var run: HostRun?
    private var monitor: NWPathMonitor?, path: NWPath?
    private var item: NSStatusItem?, timer: Timer?
    private var suspended = false
    private weak var stopping: NSWindow?
    private weak var note: Note?
    private var controller: String?, activity: NSObjectProtocol?
    private var stuck = [Date]()
    private var permission: PermissionCard?, request: (UInt32, PairingSheet)?
    private(set) var restarting = false
    var settingUp: Bool { permission != nil || restarting }
    private var status = "Off"
    private var awake: NSObjectProtocol?, reach = "On", quitting = false
    private var removing = Set<String>()
    var devices = [Allowed.Device]() {
        didSet {
            removing.formIntersection(devices.map(\.node))
            app.defaults.set(!devices.isEmpty, forKey: "Allowed") // For the first moments of the next start.
            refresh()
        }
    }
    /// Remembered, because drawing it must not open the key.
    var face: Int? {
        get { app.defaults.object(forKey: "HostFace") as? Int }
        set { if let newValue { app.defaults.set(newValue, forKey: "HostFace") } }
    }
    var enabled: Bool { app.defaults.bool(forKey: "Hosting") }

    init(_ app: App) { self.app = app }

    func launch() -> Bool {
        let event = NSAppleEventManager.shared().currentAppleEvent
        let quiet = event?.eventID == kAEOpenApplication &&
            event?.paramDescriptor(forKeyword: keyAEPropData)?.enumCodeValue == keyAELaunchedAsLogInItem
        let workspace = NSWorkspace.shared.notificationCenter
        for name in [NSWorkspace.willSleepNotification, NSWorkspace.screensDidSleepNotification,
                     NSWorkspace.sessionDidResignActiveNotification] {
            workspace.addObserver(self, selector: #selector(pause), name: name, object: nil)
        }
        for name in [NSWorkspace.didWakeNotification, NSWorkspace.screensDidWakeNotification,
                     NSWorkspace.sessionDidBecomeActiveNotification] {
            workspace.addObserver(self, selector: #selector(resume), name: name, object: nil)
        }
        let distributed = DistributedNotificationCenter.default()
        distributed.addObserver(self, selector: #selector(pause), name: .init("com.apple.screenIsLocked"), object: nil)
        distributed.addObserver(self, selector: #selector(resume), name: .init("com.apple.screenIsUnlocked"), object: nil)
        NotificationCenter.default.addObserver(self, selector: #selector(reset),
            name: NSApplication.didChangeScreenParametersNotification, object: nil)
        let resuming = PermissionStep.takeRestart(app.defaults, quiet: quiet)
        if enabled { start() }
        else if resuming && permitted {
            enable()
            // macOS asks once more when an app first records, and then about once a month. Here somebody is at the Mac.
            Task {
                guard let screen = try? await SCShareableContent.current.displays.first else { return }
                let small = SCStreamConfiguration()
                (small.width, small.height) = (16, 16)
                _ = try? await SCScreenshotManager.captureImage(contentFilter: SCContentFilter(display: screen, excludingWindows: []), configuration: small)
            }
        }
        return quiet
    }

    var row: Row {
        let status = status == "Check Tailscale" && app.tailnetOff ? "Tailscale is off" : status
        var detail = controller != nil ? "Connected" : status == "On" ? reach : status
        if !removing.isEmpty && run == nil { detail += " · Device not removed" }
        if !removing.isEmpty, !devices.isEmpty { detail += " · " + devices.map(\.name).joined(separator: ", ") }
        let blocked = status == "Check permissions" || status.hasSuffix("missing")
        return Row(id: "", name: controller ?? "Control from my devices", look: controller != nil ? .used : status == "On" ? .lit : .off,
                   status: detail, tone: controller != nil || enabled && status != "On" ? .inUse : .secondaryLabelColor,
                   button: controller != nil ? "Disconnect" : blocked ? "Allow…" : "", paired: true, face: Int32(face ?? -1))
    }

    @objc func toggle(_ sender: NSSwitch) {
        if sender.state == .off {
            if settingUp { cancelSetup(); show("Off") } else if let controller { askToStop(controller) } else { disable() }
        } else if permitted { enable() }
        else { askPermissions() }
    }

    /// The switch stays on until somebody has confirmed it. The question goes with the session it's about.
    private func askToStop(_ name: String) {
        refresh()
        guard app.small.attachedSheet == nil else { return }
        stopping = question("Stop sharing this Mac?", "This ends \(name)’s session. Only somebody at this Mac can turn it on again.",
                            "Stop Sharing", over: app.small) { [weak self] in self?.disable() }
    }

    @discardableResult private func disable() -> Bool {
        app.defaults.set(false, forKey: "Hosting")
        stop()
        do {
            if SMAppService.mainApp.status != .notRegistered { try SMAppService.mainApp.unregister() }
            show("Off")
            return true
        } catch {
            show("Off · Check Login Items")
            return false
        }
    }

    private func enable() {
        let service = SMAppService.mainApp
        do {
            if service.status != .enabled && service.status != .requiresApproval { try service.register() }
            if service.status == .requiresApproval { SMAppService.openSystemSettingsLoginItems() }
            for key in ["Hosting", "HadPermissions"] { app.defaults.set(true, forKey: key) }
            start()
        } catch { show("Off · Check Login Items") }
    }

    private func start() {
        retry = .distantPast
        item = NSStatusBar.system.statusItem(withLength: NSStatusItem.variableLength)
        item?.button?.imagePosition = .imageLeading
        let monitor = NWPathMonitor()
        self.monitor = monitor
        monitor.pathUpdateHandler = { [weak self, weak monitor] update in
            DispatchQueue.main.async {
                guard let self, let monitor, monitor === self.monitor, update != self.path else { return }
                self.path = update
                self.reset()
            }
        }
        monitor.start(queue: .global())
        timer = Timer(timeInterval: 1, target: self, selector: #selector(check), userInfo: nil, repeats: true)
        RunLoop.main.add(timer!, forMode: .common)
        show("Starting…")
    }

    private var permitted: Bool { run?.canControl(refresh: true) ?? HostRun.permitted() }
    private var usable: Bool { !suspended && availableDisplay(CGMainDisplayID()) && permitted }
    private var retry = Date.distantPast

    /// Keeps the screen on if that's wanted, and says how long this Mac can be reached.
    private func power() {
        let plugged = IOPSGetProvidingPowerSourceType(IOPSCopyPowerSourcesInfo().takeRetainedValue()).takeUnretainedValue() as String == kIOPSACPowerValue
        let keep = enabled && status == "On" && plugged && app.defaults.bool(forKey: "KeepScreenOn")
        if keep, awake == nil {
            awake = ProcessInfo.processInfo.beginActivity(options: .idleDisplaySleepDisabled, reason: "Lumen keeps the screen on")
        } else if !keep, let held = awake {
            ProcessInfo.processInfo.endActivity(held)
            awake = nil
        }
        guard controller == nil else { return } // Its session holds the screen too.
        func setting(_ key: String, _ domain: String, _ user: CFString) -> Any? {
            CFPreferencesCopyValue(key as CFString, domain as CFString, user, kCFPreferencesCurrentHost)
        }
        var held: Unmanaged<CFDictionary>?
        IOPMCopyAssertionsStatus(&held)
        let times = setting(plugged ? "AC Power" : "Battery Power", "com.apple.PowerManagement", kCFPreferencesAnyUser) as? [String: Any]
        // Never, or somebody else keeps it on.
        let on = (held?.takeRetainedValue() as? [String: Int])?[kIOPMAssertionTypePreventUserIdleDisplaySleep] ?? 0 > 0
            || times?["Display Sleep Timer"] as? Int == 0 && setting("idleTime", "com.apple.screensaver", kCFPreferencesCurrentUser) as? Int == 0
        let next = awake != nil ? "On · keeps the screen on" : on ? "On" : "On · until the screen turns off"
        if next != reach { reach = next; refresh() }
    }

    @objc private func keepScreenOn() {
        app.defaults.set(!app.defaults.bool(forKey: "KeepScreenOn"), forKey: "KeepScreenOn")
        power()
    }

    @objc func check() {
        guard enabled else { return }
        power()
        if !usable || path?.status != .satisfied {
            reset()
            show(!permitted ? "Check permissions" : path?.status != .satisfied ? "Check Tailscale" : "Paused")
            return
        }
        guard run == nil, Date() >= retry, finishRemovals() else { return }
        guard let worker = HostRun(self, vault: app.vault) else { show("Paused"); return }
        run = worker
        do {
            devices = try worker.start()
            face = worker.face
            app.tellHost()
        } catch { storageFailure() }
    }

    @objc private func pause() { suspended = true; reset(); power(); if enabled { show("Paused") } }
    @objc private func resume() { suspended = false; retry = .distantPast; check() }

    @objc private func reset() { close(ended: false) }
    /// [ended]: somebody has turned it off or quits. Otherwise this Mac may be back at once, and a viewer tries by itself.
    private func close(ended: Bool) {
        guard let old = run else { return }
        run = nil
        old.stop(ended: ended)
        _ = finishRemovals()
        if let request { dismiss(request.0) }
        if status == "On" { status = "Starting…" } // Nobody can reach it now.
        disconnected()
    }

    func prepareToQuit() {
        // Quit & Reopen can arrive before the probe answers. Save the intent
        // before AppKit closes the windows as part of termination.
        if permission?.step == .screen && AXIsProcessTrusted() {
            PermissionStep.prepareRestart(app.defaults)
        }
        permission?.stop()
    }

    func stop() {
        timer?.invalidate()
        timer = nil
        monitor?.cancel()
        monitor = nil
        path = nil
        close(ended: true)
        power()
        if let item { NSStatusBar.system.removeStatusItem(item); self.item = nil }
    }

    func ready() { show("On"); power() }
    func storageFailure() {
        retry = .distantFuture
        reset()
        show("Check Keychain")
    }
    func unavailable() {
        retry = Date() + 5
        reset()
        show("Check Tailscale")
    }

    private func show(_ value: String) {
        let value = enabled && retry == .distantFuture ? "Check Keychain" : value
        guard value != status else { return }
        status = value
        refresh()
    }

    private func refresh() {
        if app.small.isVisible { app.render() }
        app.leaveItem.title = enabled ? "Close Lumen" : "Quit Lumen" // While sharing goes on, ⌘Q doesn't quit.
        let icon = NSImage(named: controller == nil ? "MenuBar" : "MenuBarConnected")
        icon?.isTemplate = true
        item?.button?.image = icon
        item?.button?.appearsDisabled = controller == nil && status != "On"
        item?.button?.title = controller.map { " " + $0 } ?? (icon == nil ? "Lumen" : "") // Never an item that nobody can see.
        let menu = NSMenu()
        if let controller {
            menu.addItem(withTitle: "\(controller) is controlling this Mac", action: nil, keyEquivalent: "")
            menu.addItem(withTitle: "Disconnect", action: #selector(disconnect), keyEquivalent: "").target = self
        } else { menu.addItem(withTitle: status == "On" ? "This Mac can be controlled" : row.status, action: nil, keyEquivalent: "") }
        menu.addItem(.separator())
        menu.addItem(withTitle: "Open Lumen", action: #selector(openApp), keyEquivalent: "").target = self
        menu.addItem(withTitle: "Quit Lumen", action: #selector(NSApp.terminate(_:)), keyEquivalent: "").target = NSApp
        item?.menu = menu
    }

    @objc private func openApp() {
        _ = app.applicationShouldHandleReopen(NSApp, hasVisibleWindows: false)
        NSApp.activate(ignoringOtherApps: true) // After ⌘Q macOS refuses the newer call.
    }

    /// Lumen's windows have just gone. The first time it says where it is now.
    func stays() {
        guard !app.defaults.bool(forKey: "KnowsMenuBar"), let icon = item?.button?.window, let screen = icon.screen else { return }
        app.defaults.set(true, forKey: "KnowsMenuBar")
        Note("Lumen stays here and keeps sharing this Mac").show(under: NSPoint(x: icon.frame.midX, y: icon.frame.minY - 6), on: screen)
    }

    /// It asks only if quitting ends somebody's session, and never while the Mac logs out or shuts down.
    func mayQuit() -> Bool {
        let event = NSAppleEventManager.shared().currentAppleEvent, reason = AEKeyword(kAEQuitReason)
        guard let controller, !quitting, event?.attributeDescriptor(forKeyword: reason) ?? event?.paramDescriptor(forKeyword: reason) == nil else { return true }
        let parent = app.stream.isVisible ? app.stream : app.small
        if !parent.isVisible { app.showHome() }
        parent.makeKeyAndOrderFront(nil)
        NSApp.activate()
        guard parent.attachedSheet == nil else { return false }
        stopping = question("Quit Lumen?", "This ends \(controller)’s session. This Mac can’t be controlled until you open Lumen again.", "Quit", over: parent) { [weak self] in
            self?.quitting = true
            NSApp.terminate(nil)
            self?.quitting = false // Something else wants to finish first.
        }
        return false
    }

    // The session may wait up to a second for the viewer. The capture and the menu don't.
    @objc func disconnect() { capture?.end(byUser: true); disconnected() }
    func connected(_ media: HostMedia, node: String) {
        guard usable, let run, let device = devices.first(where: { $0.node == node }) else {
            lumen_media_end(media.pointer, false)
            return
        }
        let name = label(device, in: devices)
        controller = name
        activity = ProcessInfo.processInfo.beginActivity(options: [.userInitiated, .idleDisplaySleepDisabled], reason: "Lumen stream")
        refresh()
        begin(media, run)
        DispatchQueue.main.async { [self] in // The first picture doesn't wait for it. It stays, however short the session is.
            guard let screen = NSScreen.screens.first else { return } // The one that is shared.
            note?.orderOut(nil)
            let words = Note("\(name) is controlling this Mac")
            words.show(under: NSPoint(x: screen.frame.midX, y: screen.visibleFrame.maxY - 10), on: screen)
            note = words
        }
    }

    /// The part of the screen that the viewer sees from now on, in points, or all of it. A capture of its own takes over.
    func show(_ part: CGRect?) {
        guard let old = capture, let run, old.wanted != part else { return }
        old.wanted = part
        old.leave { [weak self] in
            guard let self, capture === old else { return }
            begin(old.media, run, after: old, showing: old.wanted)
        }
    }

    private func begin(_ media: HostMedia, _ run: HostRun, after old: Capture? = nil, showing part: CGRect? = nil) {
        let source = Capture(media, run: run, after: old, showing: part) { [weak self] in DispatchQueue.main.async { self?.renew(media, run) } }
        capture = source
        Task { await source.start() }
    }

    /// The encoder is stuck. With a new one the session goes on, and the viewer sees no more than a pause. The third time within
    /// a minute, the session ends.
    private func renew(_ media: HostMedia, _ run: HostRun) {
        guard let old = capture, old.media === media else { return }
        stuck = stuck.filter { $0 > Date() - 60 } + [Date()]
        guard stuck.count < 3 else { return old.end() }
        old.leave { [weak self] in
            guard let self, capture === old else { return }
            begin(media, run, after: old, showing: old.wanted)
        }
    }

    /// What this Mac's own viewer shows in front, for whoever controls this Mac.
    func tell(_ next: String, _ further: String) {
        guard let handle = run?.handle else { return }
        let (next, further) = (Array(next.utf8), Array(further.utf8))
        lumen_host_way(handle, next, next.count, further, further.count)
    }

    func disconnected() {
        for window in [app.small, app.stream] {
            if let stopping, window.attachedSheet === stopping { window.endSheet(stopping, returnCode: .abort) }
        }
        capture?.stop()
        capture = nil
        if let activity { ProcessInfo.processInfo.endActivity(activity); self.activity = nil }
        controller = nil
        refresh()
    }

    private func label(_ device: Allowed.Device, in list: [Allowed.Device]) -> String {
        list.contains { $0.name == device.name && $0.node != device.node } ? "\(device.name) (\(device.ip))" : device.name
    }

    @objc func more(_ sender: NSButton) {
        let menu = NSMenu()
        let keep = menu.addItem(withTitle: "Keep the Screen On While Plugged In", action: #selector(keepScreenOn), keyEquivalent: "")
        (keep.target, keep.state) = (self, app.defaults.bool(forKey: "KeepScreenOn") ? .on : .off)
        menu.addItem(.separator())
        let allowed: [Allowed.Device]
        do { allowed = run == nil ? try Allowed.read(app.vault.read("host-grants")) : devices }
        catch { show("Check Keychain"); return }
        menu.addItem(withTitle: allowed.isEmpty ? "No allowed devices" : "Allowed devices", action: nil, keyEquivalent: "")
        for device in allowed {
            let remove = menu.addItem(withTitle: "Remove \(label(device, in: allowed))…", action: #selector(askToRemove(_:)), keyEquivalent: "")
            (remove.target, remove.representedObject) = (self, (device.node, label(device, in: allowed)))
        }
        menu.popUp(positioning: nil, at: NSPoint(x: 0, y: sender.bounds.height), in: sender)
    }

    @objc private func askToRemove(_ sender: NSMenuItem) {
        guard let (node, name) = sender.representedObject as? (String, String), app.small.attachedSheet == nil else { return }
        _ = question("Remove \(name)?", (name == controller ? "This ends its session. " : "") + "It can’t connect to this Mac again until you pair it again.",
                     "Remove", over: app.small) { [weak self] in self?.revoke(node) }
    }

    private func revoke(_ node: String) {
        let inserted = removing.insert(node).inserted
        if let handle = run?.handle {
            guard inserted else { return }
            if !lumen_host_remove(handle, node) { reset() }
        } else if finishRemovals() {
            retry = .distantPast
            if enabled { check() } else { show("Off") }
        }
    }

    // A listener may have stopped before it processed a queued Remove. Re-read after join.
    private func finishRemovals() -> Bool {
        do {
            for node in removing { devices = try app.vault.revoke(node) }
            return true
        } catch {
            retry = .distantFuture
            show("Check Keychain")
            return false
        }
    }

    @objc func askPermissions() {
        guard !settingUp, app.canSetUpHosting else { app.render(); return }
        let again = enabled || app.defaults.bool(forKey: "HadPermissions")
        if enabled && !disable() { return }
        let card = PermissionCard(again: again) { [weak self] granted in
            guard let self else { return }
            let missing = permission?.missing ?? 0
            permission = nil
            guard granted, app.canSetUpHosting else {
                show(["Off", "Off · One permission missing", "Off · Two permissions missing"][missing])
                return
            }
            restart()
        }
        permission = card
        show("Setting up…")
        card.start()
    }

    func cancelSetup() { permission?.close() }

    private func restart() {
        restarting = true
        app.small.orderOut(nil)
        PermissionStep.prepareRestart(app.defaults)
        let config = NSWorkspace.OpenConfiguration()
        config.createsNewApplicationInstance = true
        Task {
            do {
                _ = try await NSWorkspace.shared.openApplication(at: Bundle.main.bundleURL, configuration: config)
                NSApp.terminate(nil)
            } catch {
                restarting = false
                PermissionStep.cancelRestart(app.defaults)
                show("Off")
                app.showHome()
            }
        }
    }

    func approve(_ id: UInt32, _ name: String, _ digits: String, _ icon: DeviceIcon, until end: Date) {
        let parent = app.stream.isVisible ? app.stream : app.small
        guard request == nil, usable, parent.attachedSheet == nil else {
            if let handle = run?.handle { lumen_host_dismiss(handle, id) }
            return
        }
        let window = PairingSheet(name, digits, icon, until: end, target: self, action: #selector(decide(_:)))
        request = (id, window)
        if !parent.isVisible { app.showHome() }
        parent.makeKeyAndOrderFront(nil)
        parent.beginSheet(window)
        app.settled.again()
        window.defaultButtonCell = nil
        NSApp.activate()
    }

    @objc private func decide(_ button: NSButton) {
        guard let (id, window) = request, window === button.window, let handle = run?.handle else { return }
        if button.tag == 1 && !app.settled.now { return }
        if button.tag == 1 && usable {
            lumen_host_answer(handle, id, true)
            window.waitForViewer()
            app.settled.again()
            return
        }
        if button.tag == 1 { lumen_host_dismiss(handle, id) }
        else { lumen_host_answer(handle, id, false) }
        dismiss(id)
    }

    func closing(_ parent: NSWindow) {
        if parent === app.small { cancelSetup() }
        if let (id, window) = request, window.sheetParent === parent, let handle = run?.handle {
            lumen_host_dismiss(handle, id)
            dismiss(id)
        }
    }

    func dismiss(_ id: UInt32) {
        guard let (number, window) = request, id == number else { return }
        request = nil
        window.sheetParent?.endSheet(window)
    }
}

private final class PairingSheet: NSWindow {
    private let deny: NSButton, allow: NSButton
    private let name: String, digits: String, requester: DeviceIcon
    private let left = NSTextField(labelWithString: ""), end: Date

    init(_ name: String, _ digits: String, _ requester: DeviceIcon, until end: Date, target: Hosting, action: Selector) {
        (self.name, self.digits, self.requester, self.end) = (name, digits, requester, end)
        deny = NSButton(title: "Deny", target: target, action: action)
        allow = NSButton(title: "Allow", target: target, action: action)
        super.init(contentRect: NSRect(x: 0, y: 0, width: 380, height: 264), styleMask: [.titled, .fullSizeContentView], backing: .buffered, defer: false)
        titlebarAppearsTransparent = true
        titleVisibility = .hidden
        isReleasedWhenClosed = false
        isRestorable = false
        deny.keyEquivalent = "\u{1b}"
        allow.tag = 1
        allow.bezelColor = .controlAccentColor
        page("Allow \(name) to control this Mac?", "It sees the screen and hears the sound of this Mac.\nAllow only if the code matches on \(name).")
        count()
        let timer = Timer(timeInterval: 1, repeats: true) { [weak self] timer in
            MainActor.assumeIsolated { self?.count() ?? timer.invalidate() }
        }
        RunLoop.main.add(timer, forMode: .common)
    }

    private func count() { left.stringValue = clock(until: end) }

    private func page(_ title: String, _ detail: String) {
        contentView = pairingPage(link(requester, .laptop, viewing: false, waits: !allow.isEnabled), name, title, detail, digits: digits, remaining: left, deny, allow)
    }

    func waitForViewer() {
        deny.title = "Cancel"
        (allow.title, allow.isEnabled, allow.bezelColor) = ("Waiting…", false, nil)
        page("Waiting for \(name)", "Confirmed on this Mac.")
    }
}
