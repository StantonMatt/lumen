import AppKit
import CoreVideo

@main
final class App: NSObject, NSApplicationDelegate, NSWindowDelegate, NSTextFieldDelegate {
    let small = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 410, height: 202),
                         styleMask: [.titled,.closable,.miniaturizable], backing: .buffered, defer: false)
    let stream = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1280, height: 720),
                          styleMask: [.titled,.closable,.miniaturizable,.resizable], backing: .buffered, defer: false)
    let screen = Screen(frame: .zero)
    let field = NSTextField(), primary = NSButton(title: "", target: nil, action: nil)
    let more = NSButton(frame: NSRect(x: 0, y: 0, width: 44, height: 26))
    var address: String { field.stringValue.trimmingCharacters(in: .whitespacesAndNewlines) }
    var saved: Desktop?
    private var link: Link?
    private var comparisonState = Comparison.waiting
    private var streaming = false, loadFailed = false
    private var dimensions: UInt32 = 0
    private var lastFrame: UInt32?
    private var deferredFrame: CVPixelBuffer?
    private var interruption: UInt32 = 2
    private var audio: Audio?, clipboard: Clipboard?
    private var unavailable = Set<UInt32>()
    private var watchdog: Timer?, poll: Timer?, retry: Timer?, deadline: Timer?, grace: Timer?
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
            home()
        } catch {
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

    func applicationWillTerminate(_ notification: Notification) { stop() }

    func windowShouldClose(_ sender: NSWindow) -> Bool {
        if sender === stream { cancel() }
        else { stop(); small.orderOut(nil) }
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

    func controlTextDidChange(_ notification: Notification) { primary.isEnabled = validAddress(address) }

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
            self.field.stringValue = ""
            UserDefaults.standard.removeObject(forKey: "Display")
            self.home()
        }
    }

    @objc func pair() {
        guard link == nil, validAddress(address) else { return }
        start(address, credentials: nil)
    }

    @objc func approve() {
        guard let link, link.pairing, comparisonState.approve() else { return }
        guard link.send(9, 1) else { failure(2); return }
        primary.isEnabled = false
    }

    @objc func connect() {
        guard let saved, link == nil else { return }
        start(saved.address, credentials: saved.credentials)
    }

    private func start(_ name: String, credentials: Data?) {
        if !streaming { pending(name) }
        link = Link(address: name, credentials: credentials) { [weak self] sender, event in
            guard let self, self.link === sender else { return }
            self.receive(event, sender)
        }
        if link == nil { failure(2, pairing: credentials == nil) }
    }

    private func after(_ seconds: Double, _ body: @escaping () -> Void) -> Timer {
        let timer = Timer(timeInterval: seconds, repeats: false) { _ in body() }
        RunLoop.main.add(timer, forMode: .common)
        return timer
    }

    private func receive(_ event: Link.Event, _ sender: Link) {
        switch event {
        case .code(let code):
            guard sender.pairing, comparisonState.show(code) else { failure(5); return }
            comparison(code)
            watchdog = after(120) { self.failure(6) }
        case .paired(let credentials):
            guard sender.pairing, comparisonState.canSave() else { failure(6); return }
            let desktop = Desktop(address: address, credentials: credentials)
            do { try desktop.save() } catch { failure(9); return }
            saved = desktop
            UserDefaults.standard.removeObject(forKey: "Display")
            cancel()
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
        case .audio(let bytes):
            guard screen.input != nil, !unavailable.contains(1) else { return }
            if audio == nil { audio = Audio() }
            do { try audio?.play(bytes) } catch { disable(1) }
        case .clipboard(let bytes):
            if clipboard?.receive(bytes) == false { disable(2) }
        case .unavailable(let feature): disable(feature)
        case .cursor(let shape): screen.setCursor(shape)
        case .lost(let reason):
            if streaming && (reason == 1 || reason == 2) { recover(reason) }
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
        comparisonState = .waiting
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
        finish()
        if loadFailed { small.orderOut(nil) }
        else { home() }
    }

    @objc func replace() {
        if let saved { field.stringValue = saved.address }
        entry()
    }

    private func failure(_ reason: UInt32, pairing: Bool = false, retry: Selector? = nil) {
        let adding = pairing || link?.pairing == true
        finish()
        if reason == 5 || reason == 6 {
            entry(reason == 5 ? "Pairing declined" : "Pairing expired")
            return
        }
        let issue: (String, String)
        switch reason {
        case 1: issue = ("Tailscale unavailable", "Connect to Tailscale, then retry.")
        case 3: issue = ("Another session is open", "")
        case 4: issue = ("Desktop identity changed", "Verify the desktop before pairing again.")
        case 7: issue = ("Desktop display unavailable", "")
        case 8: issue = ("HEVC video decoder unavailable", "")
        case 9: issue = ("Keychain unavailable", "Check access to your login keychain.")
        case 10: issue = ("Metal display unavailable", "")
        default: issue = ("Desktop unreachable", "Check that both devices are on Tailscale.")
        }
        clear(menu: saved != nil && reason != 4 && !adding)
        label(adding ? address : saved?.address ?? "Lumen", y: 145)
        label(issue.0, y: 107, size: 13, color: .systemRed)
        label(issue.1, y: 82, size: 12, color: .secondaryLabelColor)
        if reason == 4 {
            buttons("Pair Again…", #selector(replace))
        } else {
            let retryConnection = adding ? #selector(pair) : #selector(connect)
            buttons("Retry", retry ?? (loadFailed ? #selector(restore) : retryConnection))
        }
    }
}
