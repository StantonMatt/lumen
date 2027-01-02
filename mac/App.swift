import AppKit
import Network
import Synchronization

/// The desktop being streamed, from Connect until the session ends.
struct Session {
    let desktop: Desktop
    var started: Date?
    var drops = 0
    var dropped: Date?, retrying: Date?
    var shown = false
    var waking = false
}

final class App: NSObject, NSApplicationDelegate, NSWindowDelegate {
    let small: NSWindow, sheet: NSWindow, stream: NSWindow
    /// Still and black, right behind a stream that fills the screen. Another window there would show through at the round
    /// corners, and while it repaints, macOS shows our pictures one to three refreshes later.
    let behind = NSWindow(contentRect: .zero, styleMask: .borderless, backing: .buffered, defer: true)
    let screen = Screen(frame: .zero)
    let home = Home(frame: .zero)
    @MainActor lazy var hosting = Hosting(self)
    let quality = NSTextField(labelWithString: "")
    let corner = NSStackView()
    let leaveItem = NSMenuItem(title: "Quit Lumen", action: #selector(App.leave), keyEquivalent: "q")
    let closeItem = NSMenuItem(title: "Close", action: #selector(NSWindow.performClose(_:)), keyEquivalent: "w")
    let appsItem = NSMenuItem(title: "Open Apps", action: #selector(App.showApps), keyEquivalent: "O")
    let appsButton = NSButton(title: "Open Apps ⇧⌘O", image: NSImage(systemSymbolName: "macwindow.on.rectangle", accessibilityDescription: "Open Apps")!,
                              target: nil, action: #selector(App.showApps))
    let vault: Vault
    let defaults: UserDefaults
    let pasteboard: NSPasteboard
    private(set) var pairings = [Pairing]() {
        didSet {
            faces = Dictionary(pairings.map { pairing in
                (pairing.desktop.key, pairing.desktop.credentials.withUnsafeBytes { lumen_face($0.bindMemory(to: UInt8.self).baseAddress, $0.count) })
            }, uniquingKeysWith: { a, _ in a })
        }
    }
    private var faces = [String: Int32]()
    private(set) var infos = [String: Info]()
    private(set) var found = [(Candidate, Int)]()
    private var statuses = [String: (Status, Date)]()
    private var resolved = [String: Candidate]()
    private var failedForget = Set<String>()
    private var failures = [String: UInt32]()
    private(set) var selected: String?
    private var target: String?
    private var approval: Date?
    private(set) var later = false // The other device can't ask anybody right now.
    var drawAgain: (() -> Void)? // The page of the pairing sheet
    var compared: Bool { link?.comparison.done == true }
    private var declined = [String: Date]() // Somebody said no there. Until then it doesn't answer.
    private(set) var tailnetOff = false
    private var loadFailed = false, sheetOpen = false
    private(set) var session: Session?
    private var link: Link?
    private var network: NWPathMonitor?, path: NWPath?
    private var confirmation: NSWindow?
    var settled = Settled()
    private var begun = 0.0 // This attempt to connect.
    private var probes = [String: Link]()
    private var refresh: Timer?, countdown: Timer?
    private var streaming = false, asleep = false
    private var dimensions: UInt32 = 0
    private var lastFrame: UInt32?
    private var deferredFrame: VideoFrame?
    private var interruption: UInt32 = 2
    private var audio: Audio?, clipboard: Clipboard?
    private var offered: UInt8 = 0
    private var phone = false
    private var shape = NSSize.zero
    let portrait = NSImageView(), heading = NSTextField(labelWithString: "") // The computer, in the title bar of its picture.
    let watching = NSTextField(labelWithString: "View only")
    let remaining = NSTextField(labelWithString: "") // The time beside the digits of a pairing.
    var navigation = [NSButton]()
    private var unavailable = Set<UInt32>()
    private var watchdog: Timer?, poll: Timer?, retry: Timer?, deadline: Timer?, grace: Timer?
    private(set) var proof: Data? // For approving from here, once the other device had a moment to answer.
    private var ssh: Process?
    private var apps: Apps? { didSet { offer(apps: apps != nil) } }
    private var overlay: NSView?, notice: NSView?
    private(set) var tab: NSView?
    private(set) var names = [String]() // In the title bar: it, and then the ones after it.
    private var further = "" // What that computer shows in front itself, by its own word: names, one per line.
    private var level = Quality(), frames = 0, sampleStart = 0.0

    init(vault: Vault = Keychain(), defaults: UserDefaults = .standard, pasteboard: NSPasteboard = .general,
         window: (NSRect, NSWindow.StyleMask) -> NSWindow = {
             NSWindow(contentRect: $0, styleMask: $1, backing: .buffered, defer: false)
         }) {
        self.vault = vault
        self.defaults = defaults
        self.pasteboard = pasteboard
        small = window(NSRect(x: 0, y: 0, width: 580, height: 480), [.titled, .closable, .miniaturizable, .resizable])
        sheet = window(NSRect(x: 0, y: 0, width: 380, height: 264), [.titled, .closable])
        stream = window(NSRect(x: 0, y: 0, width: 1280, height: 720), [.titled, .closable, .miniaturizable, .resizable])
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        // Holding a letter repeats it, also on a phone. Otherwise macOS offers accents and types a second letter.
        defaults.register(defaults: ["ApplePressAndHoldEnabled": false])
        configure()
        let center = NSWorkspace.shared.notificationCenter
        center.addObserver(self, selector: #selector(sleep), name: NSWorkspace.willSleepNotification, object: nil)
        center.addObserver(self, selector: #selector(wake), name: NSWorkspace.didWakeNotification, object: nil)
        if hosting.launch() { return }
        showHome()
        NSApp.activate()
    }

    @objc func showHome() {
        if NSApp.activationPolicy() == .accessory { NSApp.setActivationPolicy(.regular) } // After ⌘Q.
        showList()
        probe()
    }

    private func showList() {
        load()
        if link == nil, !streaming { statuses = statuses.filter { Date().timeIntervalSince($0.value.1) <= 15 } } // The others are asked again right away.
        small.makeKeyAndOrderFront(nil)
        render()
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        guard !hosting.restarting else { return false }
        if streaming { stream.makeKeyAndOrderFront(nil) }
        else if !small.isVisible { showHome() }
        else { small.makeKeyAndOrderFront(nil) }
        return true
    }

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        guard hosting.mayQuit(), link?.mayCancel() != false else { return .terminateCancel }
        hosting.prepareToQuit()
        return .terminateNow
    }

    /// ⌘Q. While this Mac is shared, only what is on its screen goes: the session, the windows and the icon in the Dock.
    @MainActor @objc func leave() {
        guard hosting.enabled else { return NSApp.terminate(nil) }
        guard link?.mayCancel() != false else { return }
        end(session?.dropped == nil ? .you : .stopped)
        _ = windowShouldClose(small)
        if let question = small.attachedSheet { small.endSheet(question) }
        if NSApp.activationPolicy() == .regular { NSApp.setActivationPolicy(.accessory) }
        hosting.stays()
    }

    func applicationWillTerminate(_ notification: Notification) {
        hosting.stop()
        end(session?.dropped == nil ? .you : .stopped)
        stopProbes()
    }

    func windowShouldClose(_ sender: NSWindow) -> Bool {
        if sender === stream { cancel() }
        else if link?.mayCancel() != false {
            end(.you)
            closeSheet()
            hosting.closing(small)
            small.orderOut(nil)
            stopProbes()
        }
        return false
    }

    func windowDidChangeOcclusionState(_ notification: Notification) {
        guard (notification.object as? NSWindow) === stream else { return }
        placeBehind()
        if !stream.occlusionState.contains(.visible) {
            screen.interact {}
            apps?.close() // No titles where nobody sees the picture.
        } else { presentLatest() }
    }

    // A hidden window can block nextDrawable. Keep the final update even if
    // the desktop stays still until the window is visible again.
    private func presentLatest(live: Bool = false, retry: Bool = true) {
        guard let image = deferredFrame, stream.occlusionState.contains(.visible) else { return }
        if live ? screen.drawFrame(image) : screen.display(image) { deferredFrame = nil }
        else if retry { _ = after(0.05) { self.presentLatest(live: live, retry: false) } }
        else { failure(10) }
    }

    func windowWillBeginSheet(_ notification: Notification) { apps?.close() } // It takes the keyboard.
    func windowDidResignKey(_ notification: Notification) {
        if (notification.object as? NSWindow) === stream { screen.interact { screen.input?.release() }; tellHost() }
    }
    func windowDidBecomeKey(_ notification: Notification) {
        if (notification.object as? NSWindow) === stream { screen.interact { screen.input?.syncCaps() }; tellHost() }
    }
    /// Not behind a smaller window, where it would be seen, in full screen, where it would cover the picture, or while this
    /// Mac's own screen is shared. It goes in once the stream can be seen, so never alone or on another Space.
    func placeBehind(entering: Bool = false) {
        if let room = stream.screen?.visibleFrame, streaming, stream.isVisible, !entering,
           !stream.styleMask.contains(.fullScreen), stream.frame.insetBy(dx: -24, dy: -24).contains(room),
           MainActor.assumeIsolated({ hosting.capture == nil }) {
            behind.setFrame(room, display: true)
            if behind.parent == nil, stream.occlusionState.contains(.visible) { stream.addChildWindow(behind, ordered: .below) }
        } else if behind.parent != nil {
            stream.removeChildWindow(behind)
            behind.orderOut(nil)
        }
        // A full screen has no title bar. If somebody controls this Mac meanwhile, the name stays: they see the other computer
        // fill this one's screen, and nothing else would tell the two apart.
        let needed = streaming && stream.styleMask.contains(.fullScreen) && MainActor.assumeIsolated { hosting.capture != nil }
        if needed, tab == nil, let session { tab = nameplate(picture(session.desktop.key)) }
        else if !needed { tab?.removeFromSuperview(); tab = nil }
    }
    func applicationDidChangeScreenParameters(_ notification: Notification) { placeBehind() }
    func windowDidMove(_ notification: Notification) { placeBehind() }
    func windowDidResize(_ notification: Notification) {
        if (notification.object as? NSWindow) === small { return render() }
        apps?.close() // The list has lost its place.
        placeBehind()
        corner.isHidden = stream.frame.width < 380 // The name of the device needs the room.
        fitHeading()
    }
    func windowWillEnterFullScreen(_ notification: Notification) { placeBehind(entering: true) }
    func windowDidEnterFullScreen(_ notification: Notification) {
        if !phone { defaults.set(true, forKey: "FullScreen") }
        placeBehind()
        if screen.input != nil, tab == nil { toast(stream.title + (unavailable.isEmpty ? "" : " · " + warning)) } // The title bar is gone.
    }
    func windowDidExitFullScreen(_ notification: Notification) {
        if phone { fit() } else if streaming { defaults.set(false, forKey: "FullScreen") }
        placeBehind()
    }

    // MARK: Home

    private func load() {
        do {
            pairings = try vault.pairings()
            loadFailed = false
        } catch {
            pairings = []
            loadFailed = true
        }
        if let data = defaults.object(forKey: "Desktops") as? Data,
           let saved = try? JSONDecoder().decode([String: Info].self, from: data) { infos = saved }
        // Earlier versions kept one display size, for the single saved desktop.
        if let display = defaults.object(forKey: "Display") as? String,
           let old = pairings.first(where: { $0.accounts.contains("desktop") })?.desktop.key {
            infos[old, default: Info()].display = infos[old]?.display ?? display
            defaults.removeObject(forKey: "Display")
            persist()
        }
    }

    private func persist() {
        defaults.set(try? JSONEncoder().encode(infos), forKey: "Desktops")
    }

    var paired: [Desktop] {
        pairings.map(\.desktop).sorted { a, b in
            let (x, y) = (infos[a.key]?.used ?? .distantPast, infos[b.key]?.used ?? .distantPast)
            return x != y ? x > y : a.address < b.address
        }
    }

    private func matches(_ desktop: Desktop, _ candidate: Candidate) -> Bool {
        if let known = resolved[desktop.key] { return known.id == candidate.id }
        return desktop.same(as: candidate)
    }

    private func id(for candidate: Candidate) -> String {
        paired.first { matches($0, candidate) }?.key ?? String(candidate.id)
    }

    func render() {
        if loadFailed {
            home.center("Keychain unavailable", detail: "Check access to your login keychain.", spin: false,
                        button: "Try Again", action: #selector(showHome))
            return
        }
        let desktops = paired
        let others = found.map(\.0).filter { candidate in !desktops.contains { matches($0, candidate) } }
        if desktops.isEmpty && others.isEmpty {
            if tailnetOff {
                let help = withoutTailscale
                home.center(help.title, detail: help.detail, spin: false, button: help.button, action: #selector(openTailscale))
            } else if !defaults.bool(forKey: "Hosting") {
                home.center("Start Lumen on the other device", detail: "Looking for devices on Tailscale…", spin: true)
            } else if defaults.bool(forKey: "Allowed") { // This Mac is only controlled. It has nothing to say.
                home.show(paired: [], found: [], selected: nil)
            } else {
                home.center("Open Lumen on your other device", detail: "Then choose this Mac there.", spin: true)
            }
            return
        }
        selected = follow(selected, from: home.order, to: desktops.map(\.key) + others.map { String($0.id) })
        var rows = (desktops.map(row), others.map(row))
        for index in rows.0.indices { rows.0[index].primary = rows.0[index].id == selected && !tailnetOff }
        for index in rows.1.indices { rows.1[index].primary = rows.1[index].id == selected && !tailnetOff }
        home.show(paired: rows.0, found: rows.1, selected: selected, offline: tailnetOff)
        if small.attachedSheet == nil { small.makeFirstResponder(home) }
    }

    private func waiting(_ row: inout Row) {
        if approval == nil { (row.status, row.detail) = ("Pairing…", "") } // From here on the other device asks somebody.
        else { (row.look, row.status, row.tone, row.detail) = (.used, "Needs approval", .inUse, timeLeft + " left") }
        (row.button, row.enabled) = (row.paired ? "Pair Again…" : "Pair…", false)
    }

    var timeLeft: String {
        clock(until: approval ?? .distantPast)
    }

    private func canTakeOver(_ key: String) -> Bool {
        if failures[key] == 14 { return true }
        guard failures[key] == nil, let (status, date) = statuses[key] else { return false }
        return status == .busy(pairing: false) && Date().timeIntervalSince(date) <= 15
    }

    private func icon(_ key: String) -> DeviceIcon { infos[key]?.phone == true ? .phone : infos[key]?.laptop == true ? .laptop : .desktop }
    private func picture(_ key: String, _ look: Look = .lit) -> NSImage { mark(icon(key), look, face: faces[key] ?? -1) }

    private func row(_ desktop: Desktop) -> Row {
        let key = desktop.key, info = infos[key] ?? Info()
        var row = Row(id: key, name: desktop.address, look: .unknown, status: "Checking…", tone: .secondaryLabelColor,
                      last: info.last, button: failedForget.contains(key) ? "Forget…" : info.refused ? "Pair Again…" : "Connect", paired: true)
        let check = statuses[key]
        row.enabled = link == nil && (!tailnetOff || failedForget.contains(key))
        row.face = faces[key] ?? -1
        row.icon = icon(key)
        if target == key, case .pair = link?.request {
            waiting(&row)
        } else if target == key, link != nil {
            (row.look, row.status, row.tone, row.button, row.enabled) = (.waiting, "Connecting…", .labelColor, "Cancel", true)
        } else if info.refused && !failedForget.contains(key) {
            (row.look, row.status, row.tone) = (.lost, "Needs pairing", .stop)
            if let hint = failures[key].map({ issue($0).1 }), !hint.isEmpty { row.hint = hint }
        } else if let reason = failures[key] {
            let (title, hint) = issue(reason)
            (row.look, row.status, row.tone) = (.lost, title, .stop)
            row.hint = hint.isEmpty ? nil : hint
            if reason == 2 && info.phone == true { row.hint = "Open Lumen on the phone and tap Share." }
            if reason == 2 && info.laptop == true { row.hint = "It may be asleep, locked or not shared." }
            if reason == 14 { (row.look, row.tone, row.detail) = (.used, .inUse, "Timed out") }
        } else if tailnetOff || check.map({ Date().timeIntervalSince($0.1) > 15 || $0.0 == .unknown }) == true {
            row.status = "Status unknown"
        } else if let (status, _) = check {
            switch status {
            case .ready: (row.look, row.status, row.tone, row.detail) = (.lit, "Ready", .labelColor, info.display ?? "")
            case let .busy(pairing):
                (row.look, row.status, row.tone) = (.used, "In use", .inUse)
                if pairing { row.detail = "pairing in progress" }
            case .silent: (row.look, row.status) = (.off, info.phone == true ? "Not shared" : "No answer")
            case .offline, .refused, .unknown: (row.look, row.status) = (.off, "Offline")
            }
        }
        return row
    }

    private func row(_ candidate: Candidate) -> Row {
        var row = Row(id: String(candidate.id), name: candidate.name, look: .found, status: "Online",
                      button: "Pair…", enabled: link == nil && !tailnetOff, paired: false)
        if candidate.phone { row.icon = .phone }
        if target == row.id, case .pair = link?.request { waiting(&row) }
        return row
    }

    func select(_ id: String) {
        selected = id
        render()
        home.revealSelection()
    }

    @objc func press(_ sender: NSButton) {
        guard let id = sender.identifier?.rawValue else { return }
        selected = id
        activate(id)
    }

    func activate(_ id: String) {
        if target == id, link != nil, case .connect = link?.request {
            // The second click on Connect must not cancel. Escape does at once.
            let event = NSApp.currentEvent, escape = event?.type == .keyDown && event?.keyCode == 53
            if escape || ProcessInfo.processInfo.systemUptime - begun >= max(0.5, NSEvent.doubleClickInterval) { cancel() }
            return
        }
        if link == nil, failedForget.contains(id) { return confirmForget(id) }
        guard link == nil, !tailnetOff else { return }
        if let desktop = paired.first(where: { $0.key == id }) {
            if infos[id]?.refused == true { return pairAgain(desktop) }
            connect(desktop, takeover: canTakeOver(id))
        } else if let candidate = found.first(where: { $0.0.id == id })?.0 {
            pair(candidate)
        }
    }

    func options(_ id: String) -> NSMenu? {
        guard paired.contains(where: { $0.key == id }) else { return nil }
        let menu = NSMenu()
        menu.autoenablesItems = false
        let canConnect = link == nil && !tailnetOff && infos[id]?.refused != true
        for (title, action, enabled) in [("Connect", #selector(menuConnect(_:)), canConnect),
                                         ("Pair Again…", #selector(menuPair(_:)), link == nil && !tailnetOff),
                                         ("Forget…", #selector(forget(_:)), target != id)] {
            let item = menu.addItem(withTitle: title, action: action, keyEquivalent: "")
            (item.target, item.representedObject, item.isEnabled) = (self, id, enabled)
            if title == "Connect" { menu.addItem(.separator()) }
        }
        return menu
    }

    @objc func more(_ sender: NSButton) {
        guard let id = sender.identifier?.rawValue else { return }
        let anchor = home.convert(NSPoint(x: 0, y: sender.bounds.height + 4), from: sender)
        select(id)
        options(id)?.popUp(positioning: nil, at: anchor, in: home)
    }

    @objc private func menuConnect(_ item: NSMenuItem) {
        if let desktop = paired.first(where: { $0.key == item.representedObject as? String }) { connect(desktop) }
    }

    @objc private func menuPair(_ item: NSMenuItem) {
        if let desktop = paired.first(where: { $0.key == item.representedObject as? String }) { pairAgain(desktop) }
    }

    @objc func forget(_ item: NSMenuItem) {
        if let id = item.representedObject as? String { confirmForget(id) }
    }

    private func confirmForget(_ id: String) {
        guard let pairing = pairings.first(where: { $0.desktop.key == id }) else { return }
        _ = question("Forget \(pairing.desktop.address)?", "This removes the saved pairing on this Mac. Revoke access on the other device separately.",
                     "Forget", over: small) {
            self.probes.removeValue(forKey: id)?.stop() // A late answer must not outlive the pairing.
            if !pairing.accounts.allSatisfy(self.vault.delete) {
                self.failedForget.insert(id)
                self.failures[id] = 9
            } else {
                self.failedForget.remove(id)
                self.resolved[id] = nil
                (self.infos[id], self.statuses[id], self.failures[id]) = (nil, nil, nil)
                self.persist()
            }
            self.showHome()
        }
    }

    private var tailscale: URL? {
        ["io.tailscale.ipn.macsys", "io.tailscale.ipn.macos"].lazy
            .compactMap(NSWorkspace.shared.urlForApplication(withBundleIdentifier:)).first
    }
    var withoutTailscale: (title: String, detail: String, button: String?) {
        tailscaleHelp(app: tailscale != nil, command: ["/opt/homebrew/bin/tailscale", "/usr/local/bin/tailscale"]
            .contains(where: FileManager.default.isExecutableFile))
    }

    @objc func openTailscale() {
        NSWorkspace.shared.open(tailscale ?? URL(string: "https://tailscale.com/download/mac")!)
    }

    // Refresh statuses every 5 s while Home is visible and nothing else is running.
    private func probe() {
        refresh?.invalidate()
        guard link == nil, !streaming, !loadFailed else { return }
        refresh = after(5) { self.probe() }
        guard small.isVisible, !small.isMiniaturized, !NSApp.isHidden else { return }
        check("", .discover)
        // A legacy address may still need its Tailscale node for explicit Pair Again.
        for desktop in paired where !tailnetOff && (desktop.target == nil || infos[desktop.key]?.refused != true) {
            check(desktop.key, .check(desktop))
        }
    }

    private func check(_ key: String, _ request: Link.Request) {
        guard probes[key] == nil else { return }
        probes[key] = Link(request) { [weak self] sender, event in
            guard let self, self.probes[key] === sender else { return }
            if case let .snapshot(text, true) = event {
                // The computers. A phone takes longer to answer, so it isn't missing yet, and another list follows.
                found += (Candidate.snapshot(text) ?? []).filter { new in !self.found.contains { $0.0.id == new.id } }.map { ($0, 0) }
                return render()
            }
            self.probes[key] = nil
            sender.stop()
            switch event {
            case let .snapshot(text, _):
                guard let list = Candidate.snapshot(text) else { return }
                (tailnetOff, found) = (false, merge(found, list))
                for candidate in list {
                    guard let key = paired.first(where: { self.matches($0, candidate) })?.key,
                          (infos[key]?.phone ?? false) != candidate.phone else { continue }
                    infos[key, default: Info()].phone = candidate.phone
                    persist()
                }
            case .lost(1) where key.isEmpty: (tailnetOff, found) = (true, [])
            case let .status(code, candidate, laptop):
                if let candidate { resolved[key] = candidate }
                // Remembered, so that its picture doesn't change while it's in use or away.
                else if code == 0, (infos[key]?.laptop ?? false) != laptop { infos[key, default: Info()].laptop = laptop; persist() }
                if outdated(failures[key], by: code, phone: infos[key]?.phone == true), !failedForget.contains(key) { failures[key] = nil }
                statuses[key] = (Status(code), Date())
                if code == 4 { infos[key, default: Info()].refused = true; persist() }
            default: return
            }
            render()
        }
    }

    private func stopProbes() {
        refresh?.invalidate()
        probes.values.forEach { $0.stop() }
        probes = [:]
    }

    // MARK: Connect and pair

    var canSetUpHosting: Bool { link == nil && session == nil && small.attachedSheet == nil }

    func connect(_ desktop: Desktop, takeover: Bool = false) {
        guard link == nil, infos[desktop.key]?.refused != true else { return }
        MainActor.assumeIsolated { hosting.cancelSetup() }
        stopProbes()
        failedForget.remove(desktop.key)
        (failures[desktop.key], target, selected) = (nil, desktop.key, desktop.key)
        session = Session(desktop: desktop)
        begun = ProcessInfo.processInfo.systemUptime
        start(.connect(desktop), takeover: takeover)
        if takeover, link != nil {
            let monitor = NWPathMonitor()
            network = monitor
            monitor.pathUpdateHandler = { [weak self, weak monitor] next in
                DispatchQueue.main.async {
                    guard let self, let monitor, self.network === monitor else { return }
                    if next.status != .satisfied || self.path != nil && self.path != next { self.cancel() }
                    else { self.path = next }
                }
            }
            monitor.start(queue: .main)
        }
        if link != nil { render() }
    }

    private func pairAgain(_ desktop: Desktop) {
        guard let candidate = found.map(\.0).first(where: { matches(desktop, $0) })
                ?? resolved[desktop.key] ?? desktop.target.flatMap(Candidate.init) else {
            failures[desktop.key] = 2
            return render()
        }
        pair(candidate)
    }

    func pair(_ candidate: Candidate) {
        guard link == nil else { return }
        MainActor.assumeIsolated { hosting.cancelSetup() }
        stopProbes()
        let id = id(for: candidate)
        failedForget.remove(id)
        (failures[id], target, selected, approval) = (nil, id, id, nil)
        start(.pair(candidate)) // Its page first, or the sheet would slide in empty.
        if !sheetOpen {
            sheetOpen = true
            small.beginSheet(sheet)
            settled.again() // It has slid in only now, and its page may be the last one for a while.
        }
        render()
    }

    @objc func retryPair(_ button: NSButton) {
        if button.window === sheet, let candidate = button.cell?.representedObject as? Candidate { pair(candidate) }
    }

    private func closeSheet() {
        guard sheetOpen else { return }
        sheetOpen = false
        small.endSheet(sheet) // Comes back once it has slid out.
        if !sheetOpen { sheet.contentView = NSView() } // Else its dots would go on unseen.
    }

    private func start(_ request: Link.Request, takeover: Bool = false) {
        guard link == nil else { return }
        later = false
        if case let .pair(candidate) = request {
            if let until = declined[String(candidate.id)], until > Date() { return pause(candidate) }
            page(candidate, "Pair with \(candidate.name)", "Connecting…", busy: true)
        }
        link = Link(request, vault: vault, takeover: takeover) { [weak self] sender, event in
            guard let self, self.link === sender else { return }
            self.receive(event, sender)
        }
        if link == nil { failure(2, request: request) }
    }

    private func after(_ seconds: Double, repeats: Bool = false, _ body: @escaping () -> Void) -> Timer {
        let timer = Timer(timeInterval: seconds, repeats: repeats) { _ in body() }
        RunLoop.main.add(timer, forMode: .common)
        return timer
    }

    @objc func codesMatch(_ button: NSButton) {
        guard button.window === sheet, settled.now, let link, case .pair = link.request else { return }
        if link.comparison.confirm() { drawAgain?() }
    }

    @objc func approve(_ button: NSButton) {
        guard button.window === sheet, settled.now, let link, case let .pair(candidate) = link.request,
              let proof, ssh == nil else { return }
        page(candidate, "Approving on \(candidate.name)…", "Using this Mac’s existing SSH access.", busy: true, "Approve from This Mac")
        let process = Process(), input = Pipe(), errors = Pipe()
        let config = FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent(".ssh/config")
        process.executableURL = URL(fileURLWithPath: "/usr/bin/ssh")
        process.arguments = candidate.sshArguments((try? String(contentsOf: config, encoding: .utf8)) ?? "")
        process.environment = ["SSH_ASKPASS_REQUIRE": "never", "LC_ALL": "C"]
        process.standardInput = input
        process.standardOutput = FileHandle.nullDevice
        process.standardError = errors
        ssh = process
        process.terminationHandler = { [weak self] child in
            let message = String(decoding: errors.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self)
            DispatchQueue.main.async {
                guard let self, self.ssh === child, self.proof != nil else { return }
                self.watchdog?.invalidate()
                self.ssh = nil
                // Only the TLS handshake can report success.
                self.remoteFailure(candidate, trust: message.contains("Host key verification failed"))
            }
        }
        do {
            try input.fileHandleForWriting.write(contentsOf: proof)
            try input.fileHandleForWriting.close()
            try process.run()
            watchdog = after(12) { if process.isRunning { process.terminate() } }
        } catch {
            ssh = nil
            remoteFailure(candidate, trust: false)
        }
    }

    private func receive(_ event: Link.Event, _ sender: Link) {
        switch event {
        case let .offer(ticket):
            guard case let .connect(desktop) = sender.request, network != nil, ticket.count == 32 else { return cancel() }
            let alert = NSAlert()
            alert.messageText = "Take over \(desktop.address)?"
            alert.informativeText = "This disconnects the device that is connected now."
            let back = alert.addButton(withTitle: "Cancel")
            alert.addButton(withTitle: "Take Over").hasDestructiveAction = true
            back.keyEquivalent = "\r"
            alert.window.contentView?.addSubview(CancelOnEscape())
            confirmation = alert.window
            alert.beginSheetModal(for: small) { [weak self, weak sender] result in
                guard let self, let sender, self.link === sender, confirmation != nil else { return }
                confirmation = nil
                guard result == .alertSecondButtonReturn, let path, network?.currentPath == path else { return cancel() }
                sender.send(10, data: ticket)
            }
        case let .awaitingApproval(binding, replacing):
            guard case let .pair(candidate) = sender.request else { failure(5); return }
            approval = Date() + 120
            countdown = after(1, repeats: true) {
                self.remaining.stringValue = self.timeLeft
                self.render()
            }
            render()
            if binding.count == 6 {
                page(candidate, "Compare codes on \(candidate.name)", "Confirm only if all six digits match on \(candidate.name).",
                            digits: String(decoding: binding, as: UTF8.self), "Codes Match", #selector(codesMatch(_:)))
                return
            }
            waitThere(candidate, replacing: replacing, ssh: !binding.isEmpty)
            if !binding.isEmpty {
                watchdog = after(3) {
                    self.proof = binding
                    self.drawAgain?()
                }
            }
        case .later(let now):
            later = now
            drawAgain?()
            sender.comparison.shown(asks: !now)
        case .committing:
            later = false
            watchdog?.invalidate()
            proof = nil
            if case let .pair(candidate) = sender.request { page(candidate, "Pair with \(candidate.name)", "Saving…", busy: true, cancel: false) }
        case .paired(let credentials):
            guard case let .pair(candidate) = sender.request else { failure(5); return }
            let desktop = candidate.paired(credentials)
            let old = pairings.filter { matches($0.desktop, candidate) }
            do { try vault.save(desktop, replacing: old.flatMap(\.accounts)) } catch { failure(9); return }
            for record in old { resolved[record.desktop.key] = nil }
            // History moves with the desktop. A new pairing may be a different display.
            var info = old.first.flatMap { infos.removeValue(forKey: $0.desktop.key) } ?? Info()
            (info.refused, info.display, info.phone) = (false, nil, candidate.phone || info.phone == true)
            infos[desktop.key] = info
            persist()
            stop()
            closeSheet()
            load()
            connect(desktop)
        case .admitted(let size, let features):
            stopOffer()
            offered = features
            dimensions = size
            sampleStart = CACurrentMediaTime()
            watchDecoder()
        case .submissionFailed:
            screen.interact {}
            watchDecoder()
        case let .frame(seq, image):
            if let lastFrame, Int32(bitPattern: seq &- lastFrame) <= 0 { return }
            guard let image else {
                sender.send(8, Int32(bitPattern: seq), 1)
                screen.interact {}
                watchDecoder()
                return
            }
            lastFrame = seq
            frames += 1
            watchdog?.invalidate()
            watchdog = nil
            if streaming {
                deferredFrame = image
                presentLatest()
            } else if !screen.drawFrame(image) {
                failure(10)
                return
            }
            if screen.input == nil { resume(sender) }
            if phone, shape != image.size {
                shape = image.size
                fit()
            }
            sender.send(8, Int32(bitPattern: seq))
        case .clipboard(let bytes):
            if clipboard?.receive(bytes) == false { disable(2) }
        case .unavailable(let feature): disable(feature)
        case .cursor(let shape): screen.setCursor(shape)
        case let .quality(value): show(quality: Int(value >> 16), loss: Double(value & 0xffff) / 1000)
        case let .offers(what) where what & 1 != 0:
            apps = Apps(Int(what), button: appsButton, screen: screen,
                        send: { [weak sender] in sender?.send(11, Int32($0), Int32($1)) }, say: { [weak self] in self?.toast($0) })
        case let .apps(kind, data): apps?.receive(Int(kind), data)
        case let .way(names):
            further = names
            showNames()
            tellHost()
        case .lost(let reason):
            if streaming && (reason == 1 || reason == 2) { recover(reason) }
            else { failure(reason) }
        case .snapshot, .status, .offers: break
        }
    }

    @objc func showApps() { apps?.toggle() }

    /// The computer that has proved who it is, and after it what it only says: which one its own viewer shows, and so on.
    private func showNames() {
        names = [stream.title] + further.split(separator: "\n").map(String.init)
        fitHeading()
    }

    /// The host here tells its own viewers which computer is in front on this screen. Nobody, while it isn't or can't be used.
    func tellHost() {
        let front = screen.input != nil && stream.isKeyWindow
        MainActor.assumeIsolated { hosting.tell(front ? stream.title : "", front ? further : "") }
    }

    private func show(quality rtt: Int, loss: Double) {
        guard screen.input != nil else { return }
        let now = CACurrentMediaTime()
        let fps = Int((Double(frames) / max(0.001, now - sampleStart)).rounded())
        sampleStart = now
        frames = 0
        guard let band = level.update(rtt: rtt, loss: loss, at: now) else { return }
        let tint: NSColor = [.systemGreen, .systemOrange, .systemRed][band]
        let line = NSMutableAttributedString(string: "● ", attributes: [.foregroundColor: tint, .font: NSFont.systemFont(ofSize: 9)])
        line.append(NSAttributedString(string: "\(rtt) ms", attributes: [.foregroundColor: NSColor.secondaryLabelColor,
                                                                       .font: NSFont.systemFont(ofSize: 12)]))
        quality.attributedStringValue = line
        quality.toolTip = String(format: "Round trip %d ms · Loss %.1f%% · %d fps", rtt, loss * 100, fps)
        quality.sizeToFit()
        quality.isHidden = false
    }

    private func watchDecoder() {
        if watchdog == nil { watchdog = after(5) { self.failure(8) } }
    }

    private func resume(_ sender: Link) {
        endRecovery()
        guard var session else { return }
        if !streaming {
            streaming = true
            MainActor.assumeIsolated { hosting.closing(small) }
            small.orderOut(nil)
            home.list.subviews = [] // With the sun, which would go on moving. The next showing builds it anew.
            stopProbes()
            stream.title = session.desktop.address
            portrait.image = picture(session.desktop.key)
            phone = infos[session.desktop.key]?.phone == true
            shape = .zero
            dress(phone: phone)
            closeItem.title = "Disconnect"
            stream.animationBehavior = .none // The first picture is sharp at once.
            stream.makeKeyAndOrderFront(nil)
            stream.animationBehavior = .default
            stream.makeFirstResponder(screen)
            if !phone, defaults.object(forKey: "FullScreen") as? Bool == true, !stream.styleMask.contains(.fullScreen) {
                stream.toggleFullScreen(nil)
            } else { placeBehind() }
        }
        let resuming = session.started != nil
        var recovered: String?
        if session.started == nil { session.started = Date() }
        else if let start = session.retrying {
            if !session.waking { session.drops += 1 }
            if session.shown { recovered = "Reconnected after \(Int(Date().timeIntervalSince(start).rounded())) s" }
        }
        session.waking = false
        (session.dropped, session.retrying, session.shown) = (nil, nil, false)
        self.session = session
        var info = infos[session.desktop.key] ?? Info()
        (info.used, info.refused, info.display) = (Date(), false, "\(dimensions >> 16) × \(dimensions & 65535)")
        infos[session.desktop.key] = info
        persist()
        screen.resetWatching()
        screen.pending = { [weak sender] in sender?.pendingFrame }
        screen.restore = { [weak self] frame in
            guard let self, frame.receivedAt >= (deferredFrame?.receivedAt ?? 0) else { return }
            deferredFrame = frame
            presentLatest(live: true)
        }
        let control = !phone || offered & 16 != 0
        stream.subtitle = control ? "" : "View only"
        watching.isHidden = control
        showNames()
        navigation.forEach { $0.isEnabled = control }
        screen.input = Input(suppressing: resuming ? NSEvent.modifierFlags : [], phone: phone) { [weak self, weak sender] kind, a, b, c in
            guard let self, let sender, control else { return }
            if kind == 6 && a == 47 && !syncClipboard(sender) { return }
            sender.send(kind, a, b, c)
        }
        screen.input?.apps = apps != nil
        screen.input?.syncCaps()
        tellHost()
        if offered & 1 != 0 && audio == nil && !unavailable.contains(1) {
            let output = Audio(sender.render)
            do {
                try output.start { [weak self] in self?.disable(1) }
                audio = output
                output.routeChanged = { [weak self] in self?.screen.interact {} }
                screen.timing = { [weak output, weak sender] in (sender?.audioDelay ?? 0, output?.deviceDelay ?? 0) }
                Timer.scheduledTimer(withTimeInterval: 1, repeats: true) { [weak output, weak sender] timer in
                    guard let output, let sender else { return timer.invalidate() }
                    let delay = output.deviceDelay
                    if delay > 0 { sender.send(13, Int32(min(delay, 1) * 1000)) }
                }
            } catch { disable(1) }
        }
        if control && offered & 2 != 0 && !unavailable.contains(2) {
            clipboard = Clipboard(board: pasteboard)
            let timer = Timer(timeInterval: 0.12, repeats: true) { [weak self] _ in
                _ = self?.syncClipboard(sender)
            }
            poll = timer
            RunLoop.main.add(timer, forMode: .common)
        }
        if let recovered { toast(recovered + (unavailable.isEmpty ? "" : " · " + warning)) }
        else if !unavailable.isEmpty { toast(warning) }
    }

    // The window takes the shape of the phone's picture and turns with it. Its long side stays as it was.
    private func fit() {
        guard shape.width > 0, let room = stream.screen?.visibleFrame.size, !stream.styleMask.contains(.fullScreen) else { return }
        stream.layoutIfNeeded()
        let extra = stream.frame.height - screen.frame.height
        let scale = min(max(screen.frame.width, screen.frame.height) / max(shape.width, shape.height),
                        room.width / shape.width, (room.height - extra) / shape.height)
        var frame = stream.frame
        frame.size = NSSize(width: (shape.width * scale).rounded(), height: (shape.height * scale).rounded() + extra)
        frame.origin.y = stream.frame.maxY - frame.height
        stream.setFrame(stream.constrainFrameRect(frame, to: stream.screen), display: true)
    }

    @objc func navigate(_ button: NSButton) {
        screen.input?.tap(Int32(button.tag))
    }

    private func syncClipboard(_ sender: Link) -> Bool {
        guard clipboard?.poll({ sender.send(7, data: $0) }) == false else { return true }
        disable(2)
        return false
    }

    private func disable(_ feature: UInt32) {
        guard unavailable.insert(feature).inserted else { return }
        if feature == 1 {
            screen.timing = nil
            audio?.stop()
            audio = nil
        }
        else { poll?.invalidate(); clipboard = nil }
        if screen.input != nil { toast(warning) }
    }

    private var warning: String {
        let names = unavailable.sorted().map { $0 == 1 ? "Audio" : "Clipboard" }
        return names.joined(separator: " and ") + " unavailable"
    }

    private func toast(_ text: String) {
        notice?.removeFromSuperview()
        let view = banner(text, picture: text.hasPrefix("Reconnected") || text.hasPrefix(stream.title) ? session.map { picture($0.desktop.key) } : nil, dim: false)
        notice = view
        _ = after(3) { view.removeFromSuperview() }
    }

    private func stopOffer() {
        network?.cancel()
        (network, path) = (nil, nil)
        if let panel = confirmation {
            confirmation = nil
            small.endSheet(panel, returnCode: .abort)
        }
    }

    /// [first]: comes before the sound output and the network, which hold up the main thread until they have ended.
    private func stop(_ first: () -> Void = {}) {
        stopOffer()
        if let ssh, ssh.isRunning { ssh.terminate() }
        ssh = nil
        proof = nil
        apps?.close()
        apps = nil
        screen.resetWatching()
        (screen.pending, screen.restore, screen.timing) = (nil, nil, nil)
        screen.input?.release()
        screen.input = nil
        further = ""
        showNames()
        tellHost()
        screen.setCursor(Data())
        poll?.invalidate()
        poll = nil
        clipboard = nil
        notice?.removeFromSuperview()
        unavailable.removeAll()
        watchdog?.invalidate()
        watchdog = nil
        countdown?.invalidate()
        quality.isHidden = true
        level = Quality()
        frames = 0
        lastFrame = nil
        deferredFrame = nil
        (target, approval) = (nil, nil)
        let (sound, old) = (audio, link)
        (audio, link) = (nil, nil)
        first()
        sound?.stop()
        old?.stop()
    }

    // MARK: Drops, sleep and outcomes

    private func recover(_ reason: UInt32) {
        stop()
        interruption = reason
        if deadline == nil {
            if session?.dropped == nil { session?.dropped = Date() }
            session?.retrying = Date()
            deadline = after(10) { self.failure(self.interruption) }
            grace = after(0.3) {
                self.overlay = self.banner("Reconnecting to \(self.session?.desktop.address ?? "")…", picture: self.session.map { self.picture($0.desktop.key, .lost) }, dim: true)
                self.session?.shown = true
            }
            reconnectOnce()
        } else {
            retry = after(0.5) { self.reconnectOnce() }
        }
    }

    private func reconnectOnce() {
        guard let desktop = session?.desktop else { return }
        start(.connect(desktop))
    }

    private func endRecovery() {
        for timer in [deadline, grace, retry] { timer?.invalidate() }
        (deadline, grace, retry) = (nil, nil, nil)
        overlay?.removeFromSuperview()
        overlay = nil
    }

    // Sleep suspends the session and its retries. Waking starts a fresh retry window.
    @objc func sleep() {
        if network != nil { return cancel() }
        guard streaming, !asleep else { return }
        asleep = true
        if session?.dropped == nil {
            session?.waking = true
            session?.dropped = Date()
        }
        stop()
        endRecovery()
    }

    @objc func wake() {
        guard asleep, streaming else { return }
        asleep = false
        recover(2)
    }

    /// Record how the session ended and close the stream. Returns whether a stream was open.
    @discardableResult
    private func end(_ kind: Outcome.Kind, reason: UInt32? = nil, home: Bool = false) -> Bool {
        if let session, let started = session.started {
            let at = kind == .you ? Date() : session.dropped ?? Date()
            let outcome = Outcome(kind: kind, at: at, duration: at.timeIntervalSince(started), drops: session.drops,
                                  reason: reason.map(ending))
            infos[session.desktop.key, default: Info()].last = outcome
            persist()
            if kind == .you { statuses[session.desktop.key] = (.ready, at) }
        }
        (session, asleep) = (nil, false)
        endRecovery()
        let shown = streaming
        stop {
            guard shown else { return }
            streaming = false
            closeItem.title = "Close"
            MainActor.assumeIsolated { hosting.closing(stream) }
            placeBehind() // Never alone on the screen.
            stream.close()
            screen.clearVideo()
            guard home else { return }
            showList()
            CATransaction.flush()
        }
        return shown
    }

    @objc func cancel() {
        guard link?.mayCancel() != false else { return }
        if end(session?.dropped == nil ? .you : .stopped, home: true) { return probe() }
        if !small.isVisible { return showHome() }
        closeSheet()
        render()
        probe()
    }

    /// After a no the other device answers nothing for a minute.
    private func pause(_ candidate: Candidate) {
        let retry = page(candidate, "Pair with \(candidate.name)", "It was declined on \(candidate.name).", problem: "Pairing declined", "Try Again", #selector(retryPair(_:)), key: true)
        let show = { [weak self] in
            let left = Int((self?.declined[String(candidate.id)]?.timeIntervalSinceNow ?? 0).rounded(.up))
            (retry.isEnabled, retry.title) = (left <= 0, left > 0 ? String(format: "Try Again in %d:%02d", left / 60, left % 60) : "Try Again")
            if left <= 0 { self?.countdown?.invalidate() }
        }
        countdown?.invalidate()
        countdown = after(1, repeats: true, show)
        show()
    }

    private func failure(_ reason: UInt32, request: Link.Request? = nil) {
        let attempt = request ?? link?.request
        later = false
        if streaming {
            if let key = session?.desktop.key, reason == 3 || reason == 13 {
                statuses[key] = (.busy(pairing: false), Date())
            }
            if reason == 4, let key = session?.desktop.key { infos[key, default: Info()].refused = true }
            end(Outcome.disconnected(reason, retrying: session?.dropped != nil), reason: reason, home: true)
            probe()
            if !NSApp.isActive { NSApp.requestUserAttention(.informationalRequest) }
            return
        }
        let asked = network != nil
        stop()
        session = nil
        switch attempt {
        case let .pair(candidate):
            render()
            if reason == 15 {
                declined[String(candidate.id)] = Date() + 60
                return pause(candidate)
            }
            let (title, hint) = issue(reason)
            page(candidate, "Pair with \(candidate.name)", reason == 5 || reason == 6 ? "Unlock \(candidate.name), then try again." : hint, problem: title,
                 "Try Again", #selector(retryPair(_:)), key: true)
        case let .connect(desktop):
            if reason == 3 && !asked { // In use since the last check. Now ask. Nobody has clicked again.
                let click = begun
                connect(desktop, takeover: true)
                begun = click
                return
            }
            failures[desktop.key] = [0, 3, 13].contains(reason) ? nil : reason
            if reason == 4 {
                infos[desktop.key, default: Info()].refused = true
                persist()
            } else if reason == 3 || reason == 11 || reason == 13 {
                statuses[desktop.key] = (.busy(pairing: reason == 11), Date())
            }
            showHome()
        default: break
        }
    }
}

func issue(_ reason: UInt32) -> (String, String) {
    switch reason {
    case 1: ("Tailscale unavailable", "Connect to Tailscale, then try again.")
    case 3: ("In use by another device", "")
    case 13: ("Taken over by another device", "")
    case 14: ("In use", "")
    case 11: ("Pairing in progress", "Finish or cancel pairing on the other device.")
    case 4: ("Device identity changed", "Pair again only if you expected this change.")
    case 5, 6: ("Pairing didn’t finish", "")
    case 7: ("Display unavailable", "Check the monitor there.")
    case 17: ("Disconnected on the other device", "")
    case 8: ("Can’t decode the video", "")
    case 9: ("Keychain unavailable", "Check access to your login keychain.")
    case 10: ("Can’t show the video", "")
    default: ("Device unreachable", "Check Lumen, Tailscale and sharing there.")
    }
}

/// How an error reads at the end of a last-session line.
func ending(_ reason: UInt32) -> String {
    if reason == 3 || reason == 13 { return issue(reason).0 }
    if reason == 4 { return "pairing removed or changed" }
    let title = issue(reason).0
    return title.prefix(1).lowercased() + title.dropFirst()
}
