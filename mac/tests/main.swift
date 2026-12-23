import AppKit
import AVFoundation
import VideoToolbox
import CoreImage

var checks = 0
func check(_ value: Bool, line: UInt = #line) {
    guard value else {
        FileHandle.standardError.write(Data("Failed at line \(line)\n".utf8))
        exit(1)
    }
    checks += 1
}

for address in ["Studio", "display-1.example.", "a.b.c"] { check(validAddress(address)) }
for address in ["", ".abc", "a..b", "-abc", "abc-", "a\0b", "a b", "192.0.2.4", "::1",
                "localhost:4000", String(repeating: "a", count: 64)] { check(!validAddress(address)) }

let token = "studio/Ab1/100.64.0.7"
let longName = String(repeating: "w", count: 63)
let other = "\(longName)/Z9/fd7a:115c:a1e0::2"
check(Candidate.snapshot("")?.isEmpty == true)
check(Candidate.snapshot(token)?.first?.token == token)
let choices = Candidate.snapshot("\(token)\n\(other)")
check(choices?.map(\.name) == ["studio", longName] && choices?.last?.token == other)
for invalid in ["studio", "a/b", "/abc/100.70.0.1", "a//100.70.0.1", "a/b/127.0.0.1",
                "a\0b/id/100.64.0.1", "w" + other, token + "\n", token + "\nstudio/Ab2/100.64.0.8"] {
    check(Candidate.snapshot(invalid) == nil)
}

let legacy = try JSONDecoder().decode(Desktop.self, from: Data(#"{"address":"Studio","credentials":"AQ=="}"#.utf8))
check(legacy.valid && legacy.target == nil && legacy.credentials == Data([1]))
let candidate = Candidate(token)!
let ssh = candidate.sshArguments("""
Host studio
    HostName elsewhere
    ProxyCommand unwanted
    IdentityFile ~/.ssh/studio
Match all
    IdentityFile ~/.ssh/other
""")
check(ssh.suffix(3).prefix(2) == ["--", candidate.ip])
check(ssh.contains("~/.ssh/studio") && !ssh.contains("~/.ssh/other") && !ssh.contains("elsewhere"))
check(ssh.contains("-oStrictHostKeyChecking=yes") && ssh.contains("-oBatchMode=yes"))
let paired = candidate.paired(legacy.credentials)
let restored = try JSONDecoder().decode(Desktop.self, from: JSONEncoder().encode(paired))
check(restored.valid && restored.target == token && restored.credentials == paired.credentials)
check(!Desktop(address: "other", credentials: paired.credentials, target: token).valid)
check(!Desktop(address: "studio", credentials: Data(), target: token).valid)

// Each desktop has its own record. The legacy record stays until that desktop is saved again.
final class Memory: Vault {
    var items = [String: Data](), refuse = false
    func accounts() throws -> [String] { Array(items.keys) }
    func read(_ account: String) throws -> Data? { items[account] }
    func write(_ account: String, _ data: Data) throws {
        if refuse { throw CocoaError(.fileWriteNoPermission) }
        items[account] = data
    }
    func delete(_ account: String) -> Bool { items[account] = nil; return true }
}
do {
    let vault = Memory()
    let old = try JSONEncoder().encode(Desktop(address: "studio", credentials: Data([1]), target: token))
    (vault.items["desktop"], vault.items["unrelated"]) = (old, Data([9]))
    vault.items["pending:Ab1"] = old
    try vault.save(Candidate(other)!.paired(Data([2])), replacing: [])
    let studio = { try? vault.pairings().first { $0.desktop.key == "Ab1" } }
    check(try vault.pairings().count == 2 && studio()?.accounts == ["desktop"])
    check(vault.items["pending:Ab1"] == nil)
    vault.refuse = true
    check((try? vault.save(candidate.paired(Data([3])), replacing: ["desktop"])) == nil && vault.items["desktop"] == old)
    vault.refuse = false
    try vault.save(candidate.paired(Data([3])), replacing: studio()!.accounts)
    check(studio()?.accounts == ["desktop"] && studio()?.desktop.credentials == Data([3]))
    vault.items["desktop:Ab1"] = vault.items["desktop"]
    vault.items["desktop"] = try JSONEncoder().encode(legacy)
    check(try vault.pairings().count == 3 && legacy.key == "@studio" && legacy.same(as: candidate))
    vault.items["desktop:Zz"] = vault.items["desktop:Ab1"]
    check((try? vault.pairings()) == nil)
}

var calendar = Calendar(identifier: .gregorian)
(calendar.timeZone, calendar.locale) = (TimeZone(identifier: "UTC")!, Locale(identifier: "en_GB"))
func day(_ d: Int, _ h: Int, _ m: Int) -> Date { calendar.date(from: DateComponents(year: 2026, month: 12, day: d, hour: h, minute: m))! }
for (date, text) in [(day(17, 17, 50), "17:50"), (day(16, 9, 14), "Yesterday 09:14"), (day(15, 11, 2), "Tue 11:02"),
                     (day(12, 8, 0), "Sat 08:00"), (day(9, 8, 0), "9 Dec")] {
    check(clock(date, now: day(17, 17, 52), calendar: calendar) == text)
}
check([38, 2520, 7500, 7200].map(span) == ["38 s", "42 min", "2 h 5 min", "2 h"])
let ended = Date() - 60
for (outcome, suffix) in [(Outcome(kind: .you, at: ended, duration: 2520, drops: 1), " · 42 min · 1 drop recovered"),
                          (Outcome(kind: .failed, at: ended, duration: 2520), " · after 42 min · reconnect failed"),
                          (Outcome(kind: .stopped, at: ended, duration: 38), " · after 38 s · stopped by you"),
                          (Outcome(kind: .ended, at: ended, reason: "pairing removed or changed"), "")] {
    check(outcome.detail().hasSuffix(suffix) && outcome.detail().hasPrefix(outcome.kind == .ended ? " · pairing" : " · "))
}

let endings: [(UInt32, Bool, Outcome.Kind)] = [(13, false, .inUse), (13, true, .inUse),
                                              (3, true, .inUse), (2, true, .failed), (11, true, .failed), (17, true, .ended)]
for (code, retry, expected) in endings {
    check(Outcome.disconnected(code, retrying: retry) == expected)
}
var quality = Quality()
for (rtt, loss, time, band) in [(20, 0.0, 0.0, 0), (150, 0, 1, nil), (60, 0, 2, nil), (60, 0.02, 4.9, nil), (60, 0, 5, 1),
                                (10, 0.06, 5.5, nil), (10, 0, 6, nil), (10, 0, 9, 0)] {
    check(quality.update(rtt: rtt, loss: loss, at: time) == band)
}
check([0, 1, 2, 3, 4, 11, 12].map(Status.init) == [.ready, .unknown, .silent, .busy(pairing: false), .refused,
                                                   .busy(pairing: true), .offline])
let hosts = ["b/B1/100.64.0.2", "a/A1/100.64.0.1", "c/C1/100.64.0.3"].map { Candidate($0)! }
var shown = merge(merge([], [hosts[0], hosts[1]]), [hosts[2], hosts[1]])
check(shown.map(\.0.name) == ["b", "a", "c"] && shown[0].1 == 1)
shown = merge(shown, [hosts[1], hosts[2]])
check(shown.map(\.0.name) == ["a", "c"])
check(follow("b", from: ["x", "b", "y", "z"], to: ["x", "z"]) == "z" && follow("y", from: ["x", "y"], to: ["x"]) == "x")
check(follow(nil, from: [], to: ["x"]) == "x" && follow("x", from: [], to: ["w", "x"]) == "x")

check(Clipboard.permits([.string]))
check(Clipboard.permits([.string, .html]))
check(Clipboard.permits([.string, .html, .init("com.apple.webarchive"), .init("com.apple.WebKit.pasteboardSmartPaste")]))
check(Clipboard.permits([.string, .rtf, .init("com.apple.flat-rtfd"), .init("com.apple.traditional-mac-plain-text")]))
check(Clipboard.permits([.string, .html, .init("org.chromium.source-url")]))
check(!Clipboard.permits([.rtf]))
for type in [NSPasteboard.PasteboardType.fileURL, .init("NSFilenamesPboardType"), .init("org.lumen.remote"),
             .init("org.nspasteboard.ConcealedType"), .init("org.nspasteboard.TransientType"), .init("unknown")] {
    check(!Clipboard.permits([.string, .html, .init("com.apple.webarchive"), type]))
}
let text = String(repeating: "ñ", count: 32768)
check(Clipboard.valid(text))
for invalid in ["", "a\u{0}", text + "x"] { check(!Clipboard.valid(invalid)) }

do {
    let board = NSPasteboard.withUniqueName()
    defer { board.releaseGlobally() }
    board.clearContents()
    check(board.setString("previous", forType: .string))
    let clipboard = Clipboard(board: board)
    var sent = [Data]()
    func record(_ data: Data) -> Bool { sent.append(data); return true }
    check(clipboard.poll(record) && sent.isEmpty)
    board.clearContents()
    check(board.setString("recent", forType: .string))
    let remote = Data("remote".utf8)
    check(clipboard.receive(remote) && board.string(forType: .string) == "recent")
    check(clipboard.poll(record) && sent == [Data("recent".utf8)])
    check(clipboard.receive(remote) && board.string(forType: .string) == "remote")
    check(clipboard.poll(record) && sent.count == 1)
}

let cursors = Cursors()
let shape = Data([0,2,0,1,0,1,0,0, 255,0,0,255, 0,0,0,0])
let imageCursor = cursors.shape(shape)
check(imageCursor.hotSpot == NSPoint(x: 1, y: 0))
check(cursors.shape(shape) === imageCursor)
let scaled = cursors.shape(shape, scale: 2)
check(scaled.hotSpot == NSPoint(x: 2, y: 0) && scaled.image.size == NSSize(width: 4, height: 2))
check(cursors.shape(shape.dropLast()) === NSCursor.arrow)
check(cursors.shape(Data()) === NSCursor.arrow)

let rect = fitted(CGSize(width: 2560, height: 1440), in: CGRect(x: 0, y: 0, width: 1600, height: 1200))
check(rect == CGRect(x: 0, y: 150, width: 1600, height: 900))
var events = [[Int32]]()
do {
    let resumed = Input(suppressing: [.shift, .control]) { events.append([Int32($0), $1, $2, $3]) }
    check(resumed.key(.flagsChanged, 56, .control, repeatKey: false))
    check(resumed.key(.flagsChanged, 59, [], repeatKey: false))
    check(events.isEmpty)
    check(resumed.key(.flagsChanged, 59, .control, repeatKey: false))
    check(events == [[3,29,1,0]])
    events.removeAll()
}
let input = Input { events.append([Int32($0), $1, $2, $3]) }
input.mouse(.leftMouseDown, button: 0, at: .zero, in: rect)
input.mouse(.leftMouseDragged, button: 0, at: CGPoint(x: 100,y: 200), in: rect)
check(events.isEmpty)
input.mouse(.rightMouseDown, button: 1, at: CGPoint(x: 800, y: 600), in: rect)
input.mouse(.rightMouseDragged, button: 1, at: CGPoint(x: -50, y: 1200), in: rect)
input.mouse(.rightMouseUp, button: 1, at: CGPoint(x: 1800, y: 0), in: rect)
check(events == [[2,32768,32768,259], [1,0,0,0], [2,65535,65535,3]])
input.mouse(.scrollWheel, button: 0, at: CGPoint(x: 700,y: 500), in: rect, scroll: CGSize(width: 1,height: 1))
check(events.count == 4 && events.last == [4,120,-120,28672 << 16 | 40049])

events.removeAll()
func key(_ type: NSEvent.EventType, _ code: UInt16, _ flags: NSEvent.ModifierFlags = []) {
    check(input.key(type, code, flags, repeatKey: false))
}
key(.flagsChanged, 55, .command)
input.mouse(.mouseMoved, button: 0, at: CGPoint(x: 800, y: 600), in: rect, flags: .command)
check(events == [[1,32768,32768,0]])
events.removeAll()
key(.keyDown, 8, .command)
key(.keyUp, 8, .command)
key(.flagsChanged, 56, [.command,.shift])
key(.keyDown, 6, [.command,.shift])
check(events == [[6,46,0,0], [6,44,1,0]])
key(.flagsChanged, 56, .command)
for code: UInt16 in [12,13,48,49] { check(!input.key(.keyDown, code, .command, repeatKey: false)) }
check(!input.key(.keyDown, 3, [.command,.control], repeatKey: false))
key(.keyDown, 5, .command)
check(events.suffix(2) == [[3,125,1,0], [3,34,1,0]])
input.release()
key(.keyUp, 5)
check(events.last == [5,0,0,0])
key(.keyDown, 53)
check(events.last == [3,1,1,0])
input.release()
events.removeAll()
key(.keyDown, 0, .shift)
key(.keyUp, 0, .shift)
key(.flagsChanged, 60)
check(events == [[3,42,1,0], [3,30,1,0], [3,30,0,0], [3,42,0,0]])

do {
    // The device pulls deinterleaved stereo from the render callback, without a real device.
    var pulled = 0
    let audio = Audio { frames, left, right in
        for i in 0..<Int(frames) { left[i] = 0.25; right[i] = -0.5 }
        pulled += Int(frames)
    }
    try audio.engine.enableManualRenderingMode(.offline, format: Audio.format, maximumFrameCount: 512)
    try audio.start { fatalError("Audio restart failed") }
    let output = AVAudioPCMBuffer(pcmFormat: audio.engine.manualRenderingFormat, frameCapacity: 512)!
    check(try audio.engine.renderOffline(512, to: output) == .success && pulled >= 512)
    check(abs(output.floatChannelData![0][300] - 0.25) < 1e-4 && abs(output.floatChannelData![1][300] + 0.5) < 1e-4)
    // A device change restarts the stopped engine on main, but not once audio has stopped.
    for stopped in [false, true] {
        audio.engine.stop()
        if stopped { audio.stop() }
        var changed = false
        audio.routeChanged = { changed = true }
        NotificationCenter.default.post(name: .AVAudioEngineConfigurationChange, object: audio.engine)
        RunLoop.main.run(until: Date() + 0.1)
        check(audio.engine.isRunning == !stopped && changed == !stopped)
    }
}

do {
    typealias Queue = Watching<Int>
    func goal(_ input: Double, _ audio: Double, _ device: Double, _ path: Double, _ measured: Double = 9.99) -> Double? {
        Queue.target(now: 10, activity: input, playout: audio, device: device, path: path, measured: measured)
    }
    check(abs((goal(7, 0.06, 0.14, 0.01) ?? 0) - 0.19) < 1e-6)
    check(goal(7.001, 0.06, 0.14, 0.01) == nil)
    check(goal(7, 0.2, 0.2, 0.01) == 0.3)
    check(goal(7, 0.01, 0.02, 0.04) == 0)
    check(goal(7, 0.05, 0.1, 0.01, 9.8) == 0)
    check(goal(7, 0.05, 0.1, 0.01, 10.001) == 0)
    check(goal(7, 0.014757, 0.00125, 0.016803) == 0)
    for invalid in [0.0, -1, 1, .nan, .infinity] {
        check(goal(7, invalid, 0.1, 0.01) == 0)
        check(goal(7, 0.05, invalid, 0.01) == 0)
        check(goal(7, 0.05, 0.1, invalid) == 0)
    }
    var stats = VideoStats()
    stats.presented(4, receivedAt: 3.75, held: 0.24)
    check(abs(stats.path - 0.01) < 1e-6)

    for fps in [24, 30, 60] {
        var q = Queue(), last = -1, lastTick = 0, next = 0
        for tick in 0..<1200 {
            let now = Double(tick) / 60
            if next * 60 <= tick * fps {
                q.append(next, at: Double(next) / Double(fps))
                next += 1
            }
            let before = q.delay
            check(!q.stalled(now))
            if let (held, id) = q.due(at: now, target: 0.3) {
                check(id > last && held <= 0.3 + 1.0 / 60 + 1e-6)
                check(tick - lastTick <= 3)
                (lastTick, last) = (tick, id)
            }
            check(q.delay >= before && q.delay - before <= 0.000334)
        }
        check(q.delay == 0.3 && q.latest == next - 1 && last < next - 1)
        if fps == 60 {
            check(q.count == 18)
            for i in 0..<3 { q.append(next + i, at: 19.995 + Double(i) / 1000) }
            check(!q.stalled(20) && q.count == 20 && q.latest == next + 2)
        }
        // Missing playout tapers the hold. Input during the same gap still exits.
        let missing = goal(7, 0, 0.14, 0.01)
        check(missing == 0 && goal(10, 0, 0.14, 0.01) == nil)
        for tick in 0..<30 {
            let now = 20 + Double(tick) / 60, before = q.delay
            q.append(next + 3 + tick, at: now)
            _ = q.due(at: now, target: missing!)
            check(q.delay < before && before - q.delay <= 0.000334 && !q.stalled(now))
        }
        let reduced = q.delay
        _ = q.due(at: 20.5, target: 0.3)
        check(q.delay > reduced && q.delay - reduced <= 0.000334)
        let held = q.delay
        check(!q.stalled(21))
        _ = q.due(at: 21, target: 0)
        check(q.delay == held && q.stalled(21.7))
        q.append(next + 33, at: 21.5)
        _ = q.due(at: 21.5, target: 0)
        check(q.delay < held && held - q.delay <= 0.000334)
        q.activity = 6
        q.reset()
        check(goal(q.activity, 0.06, 0.14, 0.01)! > 0)
    }
}

func parse(_ bytes: [UInt8]) -> AccessUnit? { bytes.withUnsafeBufferPointer { AccessUnit($0) } }
let unit = parse([0,0,0,1,64,1,7,0,0,1,38,1,9,0,0,3,1])
check(unit?.sets[32] == Data([64,1,7]))
check(unit?.sample == Data([0,0,0,7,38,1,9,0,0,3,1]))
for invalid: [UInt8] in [[], [0,0,1], [0,0,1,2], [0,0,1,64,1], [1,2,3], [0,0,1,128,1]] {
    check(parse(invalid) == nil)
}

do {
    var stats = VideoStats()
    check(stats.summary(at: 2) == nil)
    stats.start = 1
    check(stats.interval.ms(95) == "-")
    stats.presented(1, receivedAt: 0.99)
    stats.presented(0, receivedAt: 1.01)
    stats.presented(1.0167, receivedAt: 1.01)
    stats.presented(1.05, receivedAt: 1.02)
    stats.presented(1.04, receivedAt: 1.035)
    stats.presented(1.25, receivedAt: 1.03)
    check(stats.toScreen.count == 5 && stats.skipped == 1 && stats.late == 2)
    check(stats.gaps == 1 && stats.reordered == 1)
    check(stats.interval.percentiles == "33.3/100+/100+")
    check(stats.active.percentiles == "16.7/33.3/33.3" && stats.jitter.ms(95) == "16.6")
    check(stats.toScreen.ms(99) == "100+")
}

// Core Image renders a plain Metal texture and a layer drawable with opposite row order.
if let device = MTLCreateSystemDefaultDevice() {
    let corners: [UInt32] = [0xffff0000, 0xff00ff00, 0xff0000ff, 0xffffff00]
    var pixels: CVPixelBuffer?
    check(CVPixelBufferCreate(nil, 2, 2, kCVPixelFormatType_32BGRA, nil, &pixels) == kCVReturnSuccess)
    let buffer = pixels!
    check(CVPixelBufferLockBaseAddress(buffer, []) == kCVReturnSuccess)
    let address = CVPixelBufferGetBaseAddress(buffer)!
    for (i, color) in corners.enumerated() {
        let offset = (i / 2) * CVPixelBufferGetBytesPerRow(buffer) + (i % 2) * 4
        address.storeBytes(of: color, toByteOffset: offset, as: UInt32.self)
    }
    CVPixelBufferUnlockBaseAddress(buffer, [])

    let layer = CAMetalLayer()
    layer.device = device
    layer.framebufferOnly = false
    let colorSpace = CGColorSpace(name: CGColorSpace.sRGB)!
    layer.colorspace = colorSpace
    let image = metalImage(buffer)
    layer.drawableSize = image.extent.size
    let drawable = layer.nextDrawable()!
    let queue = device.makeCommandQueue()!
    let command = queue.makeCommandBuffer()!
    let context = CIContext(mtlCommandQueue: queue, options: [.cacheIntermediates: false])
    context.render(image, to: drawable.texture, commandBuffer: command,
                   bounds: image.extent, colorSpace: colorSpace)

    let descriptor = MTLTextureDescriptor.texture2DDescriptor(pixelFormat: .bgra8Unorm, width: 2, height: 2, mipmapped: false)
    descriptor.storageMode = .shared
    let target = device.makeTexture(descriptor: descriptor)!
    let blit = command.makeBlitCommandEncoder()!
    blit.copy(from: drawable.texture, to: target)
    blit.endEncoding()
    command.commit()
    command.waitUntilCompleted()
    check(command.status == .completed)
    var actual = [UInt32](repeating: 0, count: 4)
    target.getBytes(&actual, bytesPerRow: 8, from: MTLRegionMake2D(0,0,2,2), mipmapLevel: 0)
    check(actual == corners)
} else {
    print("No Metal device available. Skipping the drawable orientation check.")
}

// Optional single-frame 2560x1440 Annex B fixture for headless hardware decode.
if CommandLine.arguments.count == 2 {
    let fixture = try Data(contentsOf: URL(fileURLWithPath: CommandLine.arguments[1]))
    let decoder = Decoder()
    decoder.dimensions = 2560 << 16 | 1440
    let ready = DispatchSemaphore(value: 0)
    let submitted = try fixture.withUnsafeBytes { bytes in
        try decoder.submit(bytes.bindMemory(to: UInt8.self)) { image in
            if let image, CVPixelBufferGetWidth(image) == 2560, CVPixelBufferGetHeight(image) == 1440 {
                ready.signal()
            }
        }
    }
    check(submitted && ready.wait(timeout: .now() + 5) == .success)
}
print("\(checks) checks passed")
