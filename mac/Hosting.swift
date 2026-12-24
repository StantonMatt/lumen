import AppKit
import ApplicationServices
import CoreServices
import Network
import ServiceManagement

@MainActor final class Hosting: NSObject {
    private(set) var capture: Capture? { didSet { app.placeBehind() } }
    unowned let app: App
    private(set) var run: HostRun?
    private var monitor: NWPathMonitor?, path: NWPath?
    private var item: NSStatusItem?, timer: Timer?
    private var suspended = false
    private var controller: String?, activity: NSObjectProtocol?
    private var permission: PermissionCard?, request: (UInt32, PairingSheet)?
    private(set) var restarting = false
    var settingUp: Bool { permission != nil || restarting }
    private var status = "Off"
    private var removing = Set<String>()
    var devices = [Allowed.Device]() {
        didSet { removing.formIntersection(devices.map(\.node)); refresh() }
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
        else if resuming && permitted { enable() }
        return quiet
    }

    var row: Row {
        var detail = status
        if !removing.isEmpty && run == nil { detail += " · Device not removed" }
        if !removing.isEmpty, !devices.isEmpty { detail += " · " + devices.map(\.name).joined(separator: ", ") }
        return Row(id: "", name: "Control from my devices", tint: status == "On" ? .systemGreen : enabled ? .systemOrange : .secondaryLabelColor,
                   status: detail, tone: .secondaryLabelColor, button: "", paired: true)
    }

    @objc func toggle(_ sender: NSSwitch) {
        if sender.state == .off {
            if settingUp { cancelSetup() } else { disable() }
        } else if permitted { enable() }
        else { askPermissions() }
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
            app.defaults.set(true, forKey: "Hosting")
            start()
        } catch { show("Off · Check Login Items") }
    }

    private func start() {
        retry = .distantPast
        item = NSStatusBar.system.statusItem(withLength: NSStatusItem.variableLength)
        let icon = NSApp.applicationIconImage?.copy() as? NSImage
        icon?.size = NSSize(width: 17, height: 17)
        item?.button?.image = icon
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

    @objc func check() {
        guard enabled else { return }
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
        } catch { storageFailure() }
    }

    @objc private func pause() { suspended = true; reset(); if enabled { show("Paused") } }
    @objc private func resume() { suspended = false; retry = .distantPast; check() }

    @objc private func reset() {
        guard let old = run else { return }
        run = nil
        old.stop()
        _ = finishRemovals()
        if let request { dismiss(request.0) }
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
        reset()
        if let item { NSStatusBar.system.removeStatusItem(item); self.item = nil }
    }

    func ready() { show("On") }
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
        item?.button?.title = controller.map { " " + $0 } ?? ""
        let menu = NSMenu()
        if let controller {
            menu.addItem(withTitle: "\(controller) is controlling this Mac", action: nil, keyEquivalent: "")
            menu.addItem(withTitle: "Disconnect", action: #selector(disconnect), keyEquivalent: "").target = self
            menu.addItem(.separator())
        }
        menu.addItem(withTitle: "Open Lumen", action: #selector(openApp), keyEquivalent: "").target = self
        item?.menu = menu
    }

    @objc private func openApp() {
        _ = app.applicationShouldHandleReopen(NSApp, hasVisibleWindows: false)
        NSApp.activate()
    }

    // The session may wait up to a second for the viewer. The capture and the menu don't.
    @objc private func disconnect() { capture?.end(byUser: true); disconnected() }
    func connected(_ media: HostMedia, node: String) {
        guard usable, let run, let device = devices.first(where: { $0.node == node }) else {
            lumen_media_end(media.pointer, false)
            return
        }
        controller = label(device, in: devices)
        activity = ProcessInfo.processInfo.beginActivity(options: [.userInitiated, .idleDisplaySleepDisabled], reason: "Lumen stream")
        refresh()
        let source = Capture(media, run: run)
        capture = source
        Task { await source.start() }
    }

    func disconnected() {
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
        if enabled && !permitted {
            menu.addItem(withTitle: "Check Permissions…", action: #selector(askPermissions), keyEquivalent: "").target = self
        }
        let allowed: [Allowed.Device]
        do { allowed = run == nil ? try Allowed.read(app.vault.read("host-grants")) : devices }
        catch { show("Check Keychain"); return }
        for device in allowed {
            let entry = menu.addItem(withTitle: label(device, in: allowed), action: nil, keyEquivalent: "")
            let options = NSMenu()
            entry.submenu = options
            let remove = options.addItem(withTitle: "Remove", action: #selector(revoke(_:)), keyEquivalent: "")
            remove.target = self
            remove.representedObject = device.node
        }
        if menu.items.isEmpty { menu.addItem(withTitle: "No allowed devices", action: nil, keyEquivalent: "") }
        menu.popUp(positioning: nil, at: NSPoint(x: 0, y: sender.bounds.height), in: sender)
    }

    @objc private func revoke(_ sender: NSMenuItem) {
        guard let node = sender.representedObject as? String else { return }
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

    @objc private func askPermissions() {
        guard !settingUp, app.canSetUpHosting else { app.render(); return }
        if enabled && !disable() { return }
        let card = PermissionCard { [weak self] granted in
            guard let self else { return }
            permission = nil
            guard granted, app.canSetUpHosting else { show("Off"); return }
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

    func approve(_ id: UInt32, _ name: String, _ digits: String, _ icon: DeviceIcon) {
        let parent = app.stream.isVisible ? app.stream : app.small
        guard request == nil, usable, parent.attachedSheet == nil else {
            if let handle = run?.handle { lumen_host_dismiss(handle, id) }
            return
        }
        let window = PairingSheet(name, digits, icon, target: self, action: #selector(decide(_:)))
        request = (id, window)
        if !parent.isVisible { app.showHome() }
        parent.makeKeyAndOrderFront(nil)
        parent.beginSheet(window)
        window.defaultButtonCell = nil
        NSApp.activate()
    }

    @objc private func decide(_ button: NSButton) {
        guard let (id, window) = request, window === button.window, let handle = run?.handle else { return }
        if button.tag == 1 && usable {
            lumen_host_answer(handle, id, true)
            window.waitForViewer()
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
    private let heading = NSTextField(wrappingLabelWithString: "")
    private let detail = NSTextField(wrappingLabelWithString: "")
    private let spinner = NSProgressIndicator()
    private let confirmed = NSImageView()
    private let deny: NSButton, allow: NSButton
    private let name: String

    init(_ name: String, _ digits: String, _ requester: DeviceIcon, target: Hosting, action: Selector) {
        self.name = name
        deny = NSButton(title: "Deny", target: target, action: action)
        allow = NSButton(title: "Allow", target: target, action: action)
        super.init(contentRect: .zero, styleMask: [.titled, .fullSizeContentView], backing: .buffered, defer: false)
        titlebarAppearsTransparent = true
        titleVisibility = .hidden
        isReleasedWhenClosed = false
        isRestorable = false
        let width: CGFloat = 348
        let view = NSView()
        heading.stringValue = "Allow \(name) to control this Mac?"
        heading.font = .systemFont(ofSize: 16, weight: .semibold)
        detail.stringValue = "Only if the code matches on \(name)."
        detail.font = .systemFont(ofSize: 13)
        detail.textColor = .secondaryLabelColor
        var y: CGFloat = 121
        for field in [detail, heading] {
            field.lineBreakMode = .byCharWrapping
            field.alignment = .center
            field.preferredMaxLayoutWidth = width - 36
            field.frame = NSRect(x: 18, y: y, width: width - 36, height: ceil(field.fittingSize.height))
            view.addSubview(field)
            y = field.frame.maxY + 4
        }
        let bridge = NSImageView(image: NSImage(systemSymbolName: "lock.fill", accessibilityDescription: nil)!)
        bridge.contentTintColor = .secondaryLabelColor
        bridge.frame = NSRect(x: 166, y: y + 20, width: 16, height: 16)
        view.addSubview(bridge)
        for offset in [-1, 1] {
            for dot in [14, 20, 26] {
                let point = NSView(frame: NSRect(x: CGFloat(173 + offset * dot), y: y + 27, width: 2, height: 2))
                point.wantsLayer = true
                point.layer?.cornerRadius = 1
                point.layer?.backgroundColor = NSColor.secondaryLabelColor.cgColor
                view.addSubview(point)
            }
        }
        let viewer = NSImageView(image: mark(requester))
        let laptop = NSImageView(image: mark(.laptop))
        for (icon, x) in [(viewer, 84), (laptop, 210)] {
            icon.frame = NSRect(x: CGFloat(x), y: y + 8, width: 54, height: 41)
            icon.imageScaling = .scaleProportionallyUpOrDown
            view.addSubview(icon)
        }
        spinner.frame = NSRect(x: 116, y: y + 7, width: 16, height: 16)
        spinner.style = .spinning
        spinner.controlSize = .small
        spinner.isDisplayedWhenStopped = false
        confirmed.frame = NSRect(x: 248, y: y + 7, width: 18, height: 18)
        confirmed.image = NSImage(systemSymbolName: "checkmark.circle.fill", accessibilityDescription: "Confirmed")
        confirmed.contentTintColor = .systemGreen
        confirmed.isHidden = true
        view.addSubview(spinner)
        view.addSubview(confirmed)
        let code = NSTextField(labelWithString: "\(digits.prefix(3)) \(digits.suffix(3))")
        code.font = .monospacedSystemFont(ofSize: 36, weight: .semibold)
        code.alignment = .center
        code.frame = NSRect(x: 0, y: 64, width: width, height: 45)
        view.addSubview(code)
        deny.keyEquivalent = "\u{1b}"
        allow.tag = 1
        allow.bezelColor = .controlAccentColor
        for (button, x) in [(deny, 65), (allow, 179)] {
            button.controlSize = .large
            button.frame = NSRect(x: CGFloat(x), y: 17, width: 104, height: 32)
            view.addSubview(button)
        }
        setContentSize(NSSize(width: width, height: y + 68))
        contentView = view
    }

    func waitForViewer() {
        allow.isEnabled = false
        allow.isHidden = true
        deny.title = "Cancel"
        deny.frame.origin.x = 122
        heading.stringValue = "Waiting for \(name)"
        detail.stringValue = "Confirmed on this Mac."
        confirmed.isHidden = false
        spinner.startAnimation(nil)
    }
}
