import AppKit
import ApplicationServices
import CryptoKit
import Synchronization

func availableDisplay(_ id: CGDirectDisplayID) -> Bool {
    guard id == CGMainDisplayID(), CGDisplayIsAsleep(id) == 0, CGDisplayIsActive(id) != 0,
          let session = CGSessionCopyCurrentDictionary() as? [String: Any] else { return false }
    return session[kCGSessionOnConsoleKey] as? Bool == true && session[kCGSessionLoginDoneKey] as? Bool == true &&
           session["CGSSessionScreenIsLocked"] as? Bool != true
}

final class HostMedia {
    let pointer: UnsafeRawPointer
    init(_ p: UnsafeRawPointer) { pointer = p }
    deinit { lumen_media_release(pointer) }
}

/// What a viewer asks about windows. The library takes it back with the answer, so there is always exactly one.
final class HostQuestion {
    private var reply: UnsafeMutableRawPointer?
    init(_ reply: UnsafeMutableRawPointer?) { self.reply = reply }
    /// Whether that viewer is still connected and has the list open.
    var wanted: Bool { reply.map { lumen_host_wanted($0) } ?? false }
    func answer(_ data: Data) {
        guard let reply else { return }
        self.reply = nil
        data.withUnsafeBytes { lumen_host_reply(reply, $0.bindMemory(to: UInt8.self).baseAddress, data.count) }
    }
    deinit { answer(Data()) }
}

/// One generation of the listener. Join before discarding this callback context.
final class HostRun {
    private let vault: Vault
    private let input: HostInput
    private let permissions = Mutex(InputPermissions())
    let display = CGMainDisplayID()
    let size: (width: Int, height: Int)
    private weak var owner: Hosting?
    private lazy var apps = HostApps(display, view: { [weak self] part in self?.post { $0.show(part) } }, covered: { [weak self] on in
        // Only the main thread knows whether the host still runs.
        DispatchQueue.main.async { if let handle = self?.handle { lumen_host_covered(handle, on) } }
    }) { [weak self, display] in availableDisplay(display) && self?.canControl() == true }
    private(set) var handle: UnsafeMutableRawPointer?
    private(set) var face: Int?
    /// When the viewer last scrolled or dragged. A click whose mouse slips by a pixel counts as a drag.
    let moved = Atomic(0.0)
    /// Where the viewer can click, in points.
    func sees(_ part: CGRect?) { input.sees(part) }
    var paged: Double { input.paged.load(ordering: .relaxed) }
    var typed: Double { input.typed.load(ordering: .relaxed) }

    init?(_ hosting: Hosting, vault: Vault) {
        guard let mode = CGDisplayCopyDisplayMode(display) else { return nil }
        size = HostEncoder.size(mode.pixelWidth, mode.pixelHeight)
        self.vault = vault
        input = HostInput(CGDisplayBounds(display))
        owner = hosting
    }

    func start() throws -> [Allowed.Device] {
        var key = Data()
        if let saved = try vault.read("host-identity") {
            guard !saved.isEmpty else { throw CocoaError(.fileReadCorruptFile) }
            key = saved
        }
        defer { key.resetBytes(in: 0..<key.count) }
        face = Self.face(key)
        let grants = try vault.read("host-grants")
        let devices = try Allowed.read(grants)
        let pins = grants ?? Data()
        handle = key.withUnsafeBytes { k in pins.withUnsafeBytes { p in
            lumen_host_start(UInt16(size.width), UInt16(size.height), k.bindMemory(to: UInt8.self).baseAddress, k.count,
                             p.bindMemory(to: UInt8.self).baseAddress, p.count, { context, kind, seq, raw, count in
                let run = Unmanaged<HostRun>.fromOpaque(context!).takeUnretainedValue()
                return run.event(kind, seq, UnsafeBufferPointer(start: raw, count: count))
            }, { context, packet, id, size in
                let run = Unmanaged<HostRun>.fromOpaque(context!).takeUnretainedValue()
                let media = HostMedia(packet!)
                let node = String(decoding: UnsafeBufferPointer(start: id, count: size), as: UTF8.self)
                run.post { $0.connected(media, node: node) }
            }, { context, reply, kind, id in
                let run = Unmanaged<HostRun>.fromOpaque(context!).takeUnretainedValue()
                let question = HostQuestion(reply)
                run.apps.ask(kind, id, wanted: { question.wanted }, answer: question.answer)
            }, Unmanaged.passUnretained(self).toOpaque())
        }}
        guard handle != nil else { throw CocoaError(.fileReadCorruptFile) }
        return devices
    }

    /// The landscape that the other devices see for this Mac, from its certificate, as lumen_face does.
    static func face(_ identity: Data) -> Int? {
        guard identity.count > 4 else { return nil }
        let size = identity.prefix(4).reduce(0) { $0 << 8 | Int($1) }, id = Array(SHA256.hash(data: identity.dropFirst(4).prefix(size)))
        return Int(id[0] % 3) << 3 | Int(id[1] % 8)
    }

    func stop(ended: Bool) {
        guard let handle else { return }
        lumen_host_stop(handle, ended)
        self.handle = nil
        apps.finish()
    }

    static func permitted() -> Bool { CGPreflightScreenCaptureAccess() && AXIsProcessTrusted() }

    func canControl(refresh: Bool = false) -> Bool {
        permissions.withLock { $0.allowed(refresh: refresh, probe: Self.permitted) }
    }

    private func post(_ f: @escaping @MainActor (Hosting) -> Void) {
        DispatchQueue.main.async { [weak self] in
            if let self, let owner, owner.run === self { f(owner) }
        }
    }

    private func event(_ kind: UInt32, _ seq: UInt32, _ bytes: UnsafeBufferPointer<UInt8>) -> Int32 {
        switch kind {
        case 1, 2:
            do {
                let data = Data(bytes)
                try vault.write(kind == 1 ? "host-identity" : "host-grants", data)
                if kind == 1 {
                    let face = Self.face(data)
                    post { $0.face = face }
                }
                if kind == 2 {
                    let devices = try Allowed.read(data)
                    post { $0.devices = devices }
                }
            } catch {
                post { $0.storageFailure() }
                return -1
            }
        case 3:
            guard bytes.count > 8 else { return -1 }
            let code = String(decoding: bytes.prefix(6), as: UTF8.self)
            let icon = DeviceIcon(rawValue: bytes[6]) ?? .generic
            let end = Date() + Double(bytes[7])
            let name = String(decoding: bytes.dropFirst(8), as: UTF8.self)
            post { $0.approve(seq, name, code, icon, until: end) }
        case 4: post { $0.dismiss(seq) }
        case 5: post { $0.ready() }
        case 6: post { $0.unavailable() }
        case 8: post { $0.disconnected() }
        case 9:
            guard seq == 5 || availableDisplay(display) && canControl() else {
                post { $0.check() }
                return input.apply(5, 0, 0, 0)
            }
            func arg(_ i: Int) -> UInt16 { UInt16(bytes[i]) << 8 | UInt16(bytes[i+1]) }
            let held = input.apply(seq, arg(0), arg(2), arg(4))
            if seq == 4 || seq == 1 && held & 2 != 0 { moved.store(CACurrentMediaTime(), ordering: .relaxed) }
            return held
        default: return -1
        }
        return 0
    }
}
