import AppKit

@main
final class App: NSObject, NSApplicationDelegate, NSWindowDelegate {
    let small = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 410, height: 202),
                         styleMask: [.titled,.closable,.miniaturizable], backing: .buffered, defer: false)
    let stream = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1280, height: 720),
                          styleMask: [.titled,.closable,.miniaturizable,.resizable], backing: .buffered, defer: false)
    let screen = Screen(frame: .zero)
    let more = NSButton(frame: NSRect(x: 0, y: 0, width: 44, height: 26))
    var saved: Desktop?
    private var link: Link?
    private var streaming = false, loadFailed = false
    private var dimensions: UInt32 = 0
    private var lastFrame: UInt32?
    private var deferredFrame: VideoFrame?
    private var interruption: UInt32 = 2
    private var audio: Audio?, clipboard: Clipboard?
    private var unavailable = Set<UInt32>()
    private var watchdog: Timer?, poll: Timer?, retry: Timer?, deadline: Timer?, grace: Timer?
    private var proof: Data?
    private var ssh: Process?
    private var overlay: NSView?, notice: NSView?

    static func main() {
        let app = NSApplication.shared
        let delegate = App()
        app.delegate = delegate
        app.setActivationPolicy(.regular)
        withExtendedLifetime(delegate) { app.run() }
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        configure()
        restore()
        NSApp.activate()
    }

    @objc private func restore() {
        small.makeKeyAndOrderFront(nil)
        do {
            saved = try Desktop.load()
            loadFailed = false
            if saved == nil { discover() } else { connect() }
        } catch {
            saved = nil
            loadFailed = true
            failure(9)
        }
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        if streaming { stream.makeKeyAndOrderFront(nil) }
        else if !small.isVisible { restore() }
        else { small.makeKeyAndOrderFront(nil) }
        return true
    }

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        link?.mayCancel() == false ? .terminateCancel : .terminateNow
    }

    func applicationWillTerminate(_ notification: Notification) { stop() }

    func windowShouldClose(_ sender: NSWindow) -> Bool {
        if sender === stream { cancel() }
        else if link?.mayCancel() != false { stop(); small.orderOut(nil) }
        return false
    }

    func windowDidChangeOcclusionState(_ notification: Notification) {
        if (notification.object as? NSWindow) === stream { presentLatest() }
    }

    // A hidden window can block nextDrawable. Keep the final update even if
    // the desktop stays still until the window is visible again.
    private func presentLatest(retry: Bool = true) {
        guard let image = deferredFrame, stream.occlusionState.contains(.visible) else { return }
        if screen.drawFrame(image) { deferredFrame = nil }
        else if retry { _ = after(0.05) { self.presentLatest(retry: false) } }
        else { failure(10) }
    }

    func windowDidResignKey(_ notification: Notification) { screen.input?.release() }
    func windowDidEnterFullScreen(_ notification: Notification) { UserDefaults.standard.set(true, forKey: "FullScreen") }
    func windowDidExitFullScreen(_ notification: Notification) {
        if streaming { UserDefaults.standard.set(false, forKey: "FullScreen") }
    }

    @objc func forget() {
        let alert = NSAlert()
        alert.messageText = "Forget Desktop?"
        alert.informativeText = "This removes the saved pairing on this Mac. Revoke access on the desktop separately."
        alert.addButton(withTitle: "Cancel")
        alert.addButton(withTitle: "Forget Desktop")
        alert.beginSheetModal(for: small) { result in
            guard result == .alertSecondButtonReturn else { return }
            guard Desktop.forget() else { self.failure(9, retry: #selector(self.forget)); return }
            self.saved = nil
            UserDefaults.standard.removeObject(forKey: "Display")
            self.discover()
        }
    }

    @objc func discover() {
        searching(offline: false)
        start(.discover)
    }

    @objc func pair(_ button: NSButton) {
        guard button.window === small, let candidate = button.cell?.representedObject as? Candidate else { return }
        start(.pair(candidate))
    }

    @objc func connect() {
        if let saved { start(.connect(saved)) }
    }

    private func start(_ request: Link.Request) {
        guard link == nil else { return }
        switch request {
        case .discover: break
        case let .pair(candidate): pending("Connecting to \(candidate.name)…")
        case let .connect(desktop):
            if !streaming { pending("Connecting to \(desktop.address)…") }
        }
        link = Link(request) { [weak self] sender, event in
            guard let self, self.link === sender else { return }
            self.receive(event, sender)
        }
        if link == nil { failure(2, request: request) }
    }

    private func found(_ choices: [Candidate], offline: Bool = false) {
        link?.stop()
        link = nil
        if choices.isEmpty {
            searching(offline: offline)
            watchdog = after(3) { self.start(.discover) }
        } else {
            choose(choices)
        }
    }

    private func after(_ seconds: Double, _ body: @escaping () -> Void) -> Timer {
        let timer = Timer(timeInterval: seconds, repeats: false) { _ in body() }
        RunLoop.main.add(timer, forMode: .common)
        return timer
    }

    @objc func approve(_ button: NSButton) {
        guard button.window === small, let link, case let .pair(candidate) = link.request,
              let proof, ssh == nil else { return }
        pending("Approving on \(candidate.name)…", detail: "Using this Mac’s existing SSH access.")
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
        case let .snapshot(text):
            guard case .discover = sender.request, let choices = Candidate.snapshot(text) else { failure(2); return }
            found(choices)
        case let .awaitingApproval(binding, replacing):
            guard case let .pair(candidate) = sender.request else { failure(5); return }
            pending("Approve on \(candidate.name)", detail: "Click Allow in the Lumen notification on your desktop.",
                    cancel: binding.isEmpty)
            if !binding.isEmpty {
                buttons("Approve from This Mac", nil, candidate: candidate)
                watchdog = after(3) {
                    self.proof = binding
                    self.remoteChoice(candidate, replacing: replacing)
                }
            }
        case .committing:
            watchdog?.invalidate()
            proof = nil
            pending("Pairing…", cancel: false)
        case .paired(let credentials):
            guard case let .pair(candidate) = sender.request else { failure(5); return }
            let desktop = candidate.paired(credentials)
            do { try desktop.save() } catch { failure(9); return }
            saved = desktop
            UserDefaults.standard.removeObject(forKey: "Display")
            stop()
            connect()
        case .admitted(let size):
            dimensions = size
            watchDecoder()
        case .submissionFailed:
            watchDecoder()
        case let .frame(seq, image):
            if let lastFrame, Int32(bitPattern: seq &- lastFrame) <= 0 { return }
            guard let image else {
                sender.send(8, Int32(bitPattern: seq), 1)
                watchDecoder()
                return
            }
            lastFrame = seq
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
            sender.send(8, Int32(bitPattern: seq))
        case .clipboard(let bytes):
            if clipboard?.receive(bytes) == false { disable(2) }
        case .unavailable(let feature): disable(feature)
        case .cursor(let shape): screen.setCursor(shape)
        case .lost(let reason):
            if case .discover = sender.request, reason == 1 { found([], offline: true) }
            else if streaming && (reason == 1 || reason == 2) { recover(reason) }
            else { failure(reason) }
        }
    }

    private func watchDecoder() {
        if watchdog == nil { watchdog = after(5) { self.failure(8) } }
    }

    private func resume(_ sender: Link) {
        endRecovery()
        if !streaming {
            streaming = true
            small.orderOut(nil)
            stream.title = saved?.address ?? "Lumen"
            stream.makeKeyAndOrderFront(nil)
            stream.makeFirstResponder(screen)
            if UserDefaults.standard.bool(forKey: "FullScreen"), !stream.styleMask.contains(.fullScreen) {
                stream.toggleFullScreen(nil)
            }
        }
        UserDefaults.standard.set("\(dimensions >> 16) × \(dimensions & 65535)", forKey: "Display")
        screen.input = Input { [weak self, weak sender] kind, a, b, c in
            guard let self, let sender else { return }
            if kind == 6 && a == 47 && !syncClipboard(sender) { return }
            sender.send(kind, a, b, c)
        }
        if audio == nil && !unavailable.contains(1) {
            let output = Audio(sender.render)
            do {
                try output.start { [weak self] in self?.disable(1) }
                audio = output
            } catch { disable(1) }
        }
        if !unavailable.contains(2) {
            clipboard = Clipboard()
            let timer = Timer(timeInterval: 0.12, repeats: true) { [weak self] _ in
                _ = self?.syncClipboard(sender)
            }
            poll = timer
            RunLoop.main.add(timer, forMode: .common)
        }
        if !unavailable.isEmpty { warn() }
    }

    private func syncClipboard(_ sender: Link) -> Bool {
        guard clipboard?.poll({ sender.send(7, data: $0) }) == false else { return true }
        disable(2)
        return false
    }

    private func disable(_ feature: UInt32) {
        guard unavailable.insert(feature).inserted else { return }
        if feature == 1 { audio?.stop(); audio = nil }
        else { poll?.invalidate(); clipboard = nil }
        if screen.input != nil { warn() }
    }

    private func warn() {
        notice?.removeFromSuperview()
        let names = unavailable.sorted().map { $0 == 1 ? "Audio" : "Clipboard" }
        let view = banner(names.joined(separator: " and ") + " unavailable", dim: false)
        notice = view
        _ = after(3) { view.removeFromSuperview() }
    }

    private func stop() {
        if let ssh, ssh.isRunning { ssh.terminate() }
        ssh = nil
        proof = nil
        screen.input?.release()
        screen.input = nil
        screen.setCursor(Data())
        audio?.stop()
        audio = nil
        poll?.invalidate()
        poll = nil
        clipboard = nil
        notice?.removeFromSuperview()
        unavailable.removeAll()
        watchdog?.invalidate()
        watchdog = nil
        lastFrame = nil
        deferredFrame = nil
        link?.stop()
        link = nil
    }

    private func recover(_ reason: UInt32) {
        stop()
        interruption = reason
        if deadline == nil {
            deadline = after(10) { self.failure(self.interruption) }
            grace = after(0.3) { self.overlay = self.banner("Reconnecting…", dim: true) }
            connect()
        } else {
            retry = after(0.5) { self.connect() }
        }
    }

    private func endRecovery() {
        deadline?.invalidate()
        deadline = nil
        grace?.invalidate()
        grace = nil
        retry?.invalidate()
        retry = nil
        overlay?.removeFromSuperview()
        overlay = nil
    }

    private func finish() {
        stop()
        endRecovery()
        if streaming {
            streaming = false
            stream.close()
            screen.clearVideo()
            small.makeKeyAndOrderFront(nil)
        }
    }

    @objc func cancel() {
        guard link?.mayCancel() != false else { return }
        finish()
        if let saved, !loadFailed { home(saved) }
        else { small.orderOut(nil) }
    }

    private func failure(_ reason: UInt32, retry: Selector? = nil, request: Link.Request? = nil) {
        let attempt = request ?? link?.request
        finish()
        var candidate: Candidate?
        var action = loadFailed ? #selector(restore) : #selector(connect)
        switch attempt {
        case .discover: action = #selector(discover)
        case let .pair(choice):
            candidate = choice
            action = #selector(pair(_:))
        default: break
        }
        let issue: (String, String)
        switch reason {
        case 1: issue = ("Tailscale unavailable", "Connect to Tailscale, then retry.")
        case 3: issue = ("Another session is open", "End the other stream before connecting.")
        case 11: issue = ("Pairing in progress", "Finish or cancel pairing in Lumen on the Mac, then try again.")
        case 4: issue = ("Desktop identity changed", "Pair again only if you expected this change.")
        case 5: issue = ("Pairing declined", "")
        case 6: issue = ("Pairing expired", "Make sure the desktop is unlocked, then retry.")
        case 7: issue = ("Desktop display unavailable", "")
        case 8: issue = ("HEVC video decoder unavailable", "")
        case 9: issue = ("Keychain unavailable", "Check access to your login keychain.")
        case 10: issue = ("Metal display unavailable", "")
        default: issue = ("Desktop unreachable", "Check that both devices are on Tailscale.")
        }
        clear(menu: saved != nil && reason != 4 && candidate == nil)
        label(candidate?.name ?? saved?.address ?? "Lumen", y: 145)
        label(issue.0, y: 107, size: 13, color: .systemRed)
        label(issue.1, y: 82, size: 12, color: .secondaryLabelColor)
        if reason == 4 {
            buttons("Pair Again…", #selector(discover))
        } else {
            buttons("Retry", retry ?? action, candidate: candidate)
        }
    }
}
