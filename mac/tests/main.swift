import AppKit
import AVFoundation
import Synchronization
import VideoToolbox

var checks = 0
func check(_ value: Bool, line: UInt = #line) {
    guard value else {
        FileHandle.standardError.write(Data("Failed at line \(line)\n".utf8))
        exit(1)
    }
    checks += 1
}

// This test executable stands in for Lumen. No real privacy API is called.
if CommandLine.arguments.dropFirst().elementsEqual(["--preflight-screen"]) { exit(0) }
try MainActor.assumeIsolated {
    let probe = ScreenProbe()
    var replies = [Int]()
    try probe.check { replies.append(1) }
    probe.cancel()
    try probe.check { replies.append(2) }
    try probe.check { replies.append(3) }
    let limit = Date() + 5
    while replies.isEmpty && Date() < limit { RunLoop.main.run(until: Date() + 0.05) }
    check(replies == [2])
}

do {
    let start = ContinuousClock.now
    var wait = RestartWait()
    check(wait.next(dialog: false, now: start) == .wait)
    check(wait.next(dialog: true, now: start + .seconds(1)) == .wait)
    check(wait.next(dialog: true, now: start + .seconds(8)) == .wait)
    check(wait.next(dialog: false, now: start + .seconds(9)) == .wait)
    check(wait.next(dialog: false, now: start + .seconds(11)) == .restart)
    var stuck = RestartWait()
    check(stuck.next(dialog: true, now: start) == .wait)
    check(stuck.next(dialog: true, now: start + .seconds(120)) == .cancel)

    var permission = InputPermissions()
    var probes = 0
    func granted() -> Bool { probes += 1; return probes == 1 }
    check(permission.allowed(refresh: true, now: start, probe: granted))
    check(permission.allowed(now: start + .milliseconds(999), probe: granted) && probes == 1)
    check(!permission.allowed(now: start + .seconds(1), probe: granted) && probes == 2)
    check(permission.allowed(now: start + .seconds(2)) { true })
    check(!permission.allowed(refresh: true, now: start + .milliseconds(2100)) { false })
    check(!permission.allowed(now: start + .milliseconds(2200)) { false })
}

do {
    check(PermissionStep.next(input: false, screen: false) == .input)
    check(PermissionStep.next(input: false, screen: true) == .input)
    check(PermissionStep.next(input: true, screen: false) == .screen)
    check(PermissionStep.next(input: true, screen: true) == nil)

    // Only in memory. For a suite of its own, macOS leaves an empty file behind, and writes it again if it's deleted.
    final class Defaults: UserDefaults {
        var values = [String: Any]()
        override func object(forKey key: String) -> Any? { values[key] }
        override func set(_ value: Any?, forKey key: String) { values[key] = value }
        override func removeObject(forKey key: String) { values[key] = nil }
    }
    let defaults = Defaults(suiteName: nil)!
    let now = Date()
    for (delay, quiet, resume) in [(2.0, false, true), (20, false, false), (-1, false, false), (1, true, false)] {
        PermissionStep.prepareRestart(defaults, now: now)
        check(PermissionStep.takeRestart(defaults, quiet: quiet, now: now + delay) == resume)
        check(!PermissionStep.takeRestart(defaults, quiet: false, now: now))
    }
    PermissionStep.prepareRestart(defaults)
    PermissionStep.cancelRestart(defaults)
    check(!PermissionStep.takeRestart(defaults, quiet: false))
    check(defaults.values.isEmpty)

    let display = CGRect(x: -1024, y: 60, width: 1024, height: 768)
    let pane = CGRect(x: -920, y: 180, width: 800, height: 640)
    let below = PermissionStep.frame(by: pane, in: display)!
    check(display.contains(below) && below.maxY < pane.minY && below.midX == pane.midX)
    for dx: CGFloat in [-104, 120] {
        let moved = pane.offsetBy(dx: dx, dy: -75)
        let side = PermissionStep.frame(by: moved, in: display)!
        check(display.contains(side) && (dx < 0 ? side.minX > moved.maxX : side.maxX < moved.minX))
    }
    let centered = CGRect(x: -912, y: 132, width: 800, height: 624)
    check(PermissionStep.frame(by: centered, in: display)!.maxY < centered.minY)
    let low = pane.offsetBy(dx: 0, dy: -120)
    check(PermissionStep.frame(by: low, in: display)!.minY > low.maxY)
    check(PermissionStep.frame(by: display, in: display) == nil)
}

for (w, h, target) in [(3420, 2214, (1920, 1242)), (2214, 3420, (1242, 1920)),
                       (2560, 2560, (1920, 1920)), (1440, 900, (1440, 900))] {
    check(HostEncoder.size(w, h) == target)
}
// Maximized, full screen, larger, a small window, nonsense.
for (shown, target) in [((2065, 1335), (2062, 1334)), ((2560, 1440), (2224, 1440)), ((5120, 2880), (2226, 1442)),
                        ((1280, 700), (1920, 1242)), ((1, 0), (1920, 1242)), ((65535, 65535), (2226, 1442))] {
    check(HostEncoder.size(3420, 2214, shown: UInt32(shown.0 << 16 | shown.1)) == target)
}
check(HostEncoder.size(1440, 900, shown: 2560 << 16 | 1440) == (1440, 900))

// The start of a slice from VideoToolbox: a whole picture, two with a usual set of references, one with a list of them, two small
// repairs, and one cut short.
for (slice, head) in [("2801af0b58271a730ddfb219e7f79abb", (0, 0, 37)), ("0201d00dd310758271a2150848b5c598", (13, 1, 33)),
                      ("0201d021d3106582716fe568bd1641239b72ff3e6d1e2b37", (33, 1, 32)), ("0201d01d067aaaa918816b04e2e42058", (29, 1, 37)),
                      ("0201d02204cbaaa98832c138d1d104784b224b1888c24702", (34, 5, 32)),
                      ("0201d07e1c5e620ab04e39f734df972e4b9523a3c194b054", (126, 11, 31)), ("0201d00dd310", nil)] as [(String, (Int, Int, Int)?)] {
    let hex = Array(slice), bytes = stride(from: 0, to: hex.count, by: 2).map { UInt8(String(hex[$0...$0 + 1]), radix: 16)! }
    check(HostEncoder.head(bytes) == head.map { HostEncoder.Head(number: $0, back: $1, quantizer: $2) })
}

// Which picture a small repair builds on. Only one that the viewer has shown counts, and that the encoder has heard of in time.
do {
    func head(_ number: Int, _ back: Int = 1) -> HostEncoder.Head { .init(number: number & 2047, back: back, quantizer: 30) }
    var r = Repairs()
    r.left(1, head(0, 0), token: 101)
    check(!r.ready && r.base(head(4, 4)) == nil)
    for id in 2...40 {
        r.left(UInt32(id), head(id - 1), token: 100 + id)
        if id > 2 { check(r.seen(UInt32(id - 2)) == 98 + id && r.seen(UInt32(id - 2)) == nil) }
    }
    check(r.ready && r.base(head(42, 5)) == 38 && r.base(head(42, 4)) == nil && r.base(nil) == nil)
    r.left(42, head(40), token: nil) // Number 41 never left, and this one can't be confirmed.
    for id in 43...2_100 { r.left(UInt32(id), head(id - 2), token: 100 + id) }
    check(r.seen(2_042) == nil && r.base(head(2_098, 2_061)) == 38) // Too late, so 38 stays the last one.
    check(r.seen(2_092) == 2_192 && r.base(head(2_102, 12)) == 2_092) // The numbers have begun again meanwhile.
    r.left(2_101, head(0, 0), token: 1)
    check(!r.ready && r.base(head(2, 2)) == nil)
    for (finest, moves, last, limit) in [(30, true, 30, 36), (1, false, 26, 26), (1, false, nil, 30), (40, false, 30, 40)] {
        check(Repairs.limit(finest, moves: moves, last: last) == limit)
    }
}

// The order of events decides how finely the next picture may be drawn, and how often the last one goes out again.
// l: a letter or a clock, s: a scrolled picture, k: one after Page Down, m: one that moves without input, M: such a one that is late,
// x: a repeat that the encoder left out, r: a picture that answers a loss, w: a small window, -: 0.4 s of rest, .: 5 s of rest,
// c: 5 s with a blinking cursor. Written as limits, and repeats after each rest. On a fast link three of them are large.
for (events, bitrate, expected) in [
    ("llllss.", 15_800_000, "1 1 1 1 30 30 x7"), // Type, then scroll.
    ("llllss.ss.", 15_800_000, "1 1 1 1 30 30 x7 30 30 x7"), // And scroll again.
    ("ss.lss.", 15_800_000, "30 30 x7 1 30 30 x7"),
    ("ss.mmm.", 15_800_000, "30 30 x7 30 30 30 x7"), // From a sharp page, a movement that nothing announces is drawn like any other.
    ("llllMmm.", 15_800_000, "1 1 1 1 1 30 30 x7"), // It follows once a picture was late.
    ("M.m.", 15_800_000, "1 x7 30 x7"), // So is the next page, and then it gets sharp.
    ("llllsxm.", 15_800_000, "1 1 1 1 30 1 1 x7"), // A repeat that was left out is no movement.
    ("lllls-s.", 15_800_000, "1 1 1 1 30 x7 30 x7"),
    ("lllls-s.", 4_400_000, "1 1 1 1 30 x0 30 x8"), // A slower link waits for a full second of rest.
    ("llllMmm.", 4_400_000, "1 1 1 1 1 1 1 x0"),
    ("llllkk.", 15_800_000, "1 1 1 1 30 30 x7"), // Page Down after typing, as with the wheel.
    ("llllkk.kk.ss.kk.", 15_800_000, "1 1 1 1 30 30 x7 30 30 x7 30 30 x7 30 30 x7"), // And the next one, on the page that got fine again.
    ("kkrkk.", 15_800_000, "1 1 1 1 x7"), // A loss while reading makes nothing fine.
    ("kk.lkk.", 15_800_000, "1 1 x7 1 30 30 x7"), // While reading, every page gets fine.
    ("w.w-l.", 15_800_000, "1 x7 1 x7 1 x0"), // So does a small window, and a letter needs nothing.
    ("wllll.", 15_800_000, "1 30 30 30 30 x7"), // Letters don't hold it up, and don't bring the sharpness themselves.
    ("llllsc", 4_400_000, "1 1 1 1 30 x8"), // Nor does a cursor on a slower link.
    ("lrc", 4_400_000, "1 x10"), // A loss there makes the page coarse, so it gets sharp again.
    ("lrss.", 4_400_000, "1 30 30 x0"), // Unless something moves.
] {
    var movement = Movement(), now = 10.0, seen = [String]()
    let screen = CGSize(width: 1920, height: 1242), letter = CGRect(x: 9, y: 9, width: 20, height: 30), half = CGRect(x: 0, y: 0, width: 960, height: 1242)
    let window = CGRect(x: 0, y: 0, width: 480, height: 480)
    for event in events {
        if "-.c".contains(event) {
            var repeats = 0
            for tick in 1...(event == "-" ? 12 : 150) {
                now += 1.0 / 30
                if event == "c" && tick % 16 == 0 {
                    movement.changed([letter], of: screen, waiting: false, typing: false, at: now)
                    _ = movement.next(new: true, sinceInput: 9, sinceKey: 9, bitrate: bitrate, at: now)
                }
                guard movement.again(at: now) else { continue }
                _ = movement.next(new: false, sinceInput: 9, sinceKey: 9, bitrate: bitrate, at: now)
                movement.repeated(repeats < 3 ? 45_000 : 2_000)
                repeats += 1
            }
            seen.append("x\(repeats)")
            continue
        }
        now += 1.0 / 60
        if event == "r" {
            _ = movement.next(new: false, sinceInput: 9, sinceKey: 9, bitrate: bitrate, at: now)
            movement.sharpen(at: now, lost: true)
            continue
        }
        if event != "x" { movement.changed([event == "l" ? letter : event == "w" ? window : half], of: screen, waiting: false, typing: event == "l", at: now) }
        else { _ = movement.next(new: false, sinceInput: 9, sinceKey: 9, bitrate: bitrate, at: now) }
        let (finest, moves) = movement.next(new: true, sinceInput: event == "s" || event == "x" ? 0.02 : 9,
                                            sinceKey: event == "k" ? 0.02 : 9, bitrate: bitrate, at: now)
        if moves { movement.took(event == "M" ? 0.2 : 0.01, asked: now) }
        seen.append("\(finest)")
    }
    check(seen.joined(separator: " ") == expected)
}

do { // A page in parts. Lines of 12 rows of noise, 12 rows apart, so a clean cut is one between them.
    func screen(_ seed: UInt64, up: Int = 0) -> CVPixelBuffer {
        var made: CVPixelBuffer?, r = seed
        CVPixelBufferCreate(nil, 320, 640, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, nil, &made)
        CVPixelBufferLockBaseAddress(made!, [])
        defer { CVPixelBufferUnlockBaseAddress(made!, []) }
        for plane in 0..<2 {
            let p = CVPixelBufferGetBaseAddressOfPlane(made!, plane)!, stride = CVPixelBufferGetBytesPerRowOfPlane(made!, plane)
            for y in 0..<640 >> plane {
                memset(p + y * stride, plane == 0 ? 200 : 128, 320)
                if plane == 0 && (y + up) % 24 >= 12 { for x in 0..<320 { r = r &* 6364136223846793005 &+ 1442695040888963407; p.storeBytes(of: UInt8(r >> 57), toByteOffset: y * stride + x, as: UInt8.self) } }
            }
        }
        return made!
    }
    func rows(_ image: CVPixelBuffer) -> [Data] {
        CVPixelBufferLockBaseAddress(image, .readOnly)
        defer { CVPixelBufferUnlockBaseAddress(image, .readOnly) }
        return (0..<640).map { Data(bytes: CVPixelBufferGetBaseAddressOfPlane(image, 0)! + $0 * CVPixelBufferGetBytesPerRowOfPlane(image, 0), count: 320) }
    }
    let old = screen(1), new = screen(2), typed = screen(2), was = rows(old), is_ = rows(new), blank = is_[0]
    CVPixelBufferLockBaseAddress(typed, [])
    memset(CVPixelBufferGetBaseAddressOfPlane(typed, 0)! + 590 * CVPixelBufferGetBytesPerRowOfPlane(typed, 0) + 40, 20, 8)
    CVPixelBufferUnlockBaseAddress(typed, [])

    let page = Page(width: 320, height: 640)
    _ = page.whole(old)
    check(page.start(new, bitrate: 50_000_000, coarse: false).image === new && !page.open) // It leaves soon enough.
    _ = page.whole(old)
    var done = 0, parts = 0, image = page.start(new, bitrate: 400_000, coarse: false).image
    while page.open {
        let now = rows(image), top = now.indices.first { now[$0] != is_[$0] } ?? 640
        // From the top, further each time, and never through a line of either page.
        check(top > done && zip(now, was).dropFirst(top).allSatisfy { $0 == $1 || $0 == blank } && (now[top - 1] == blank || is_[top] == blank))
        check((0..<26).allSatisfy { line in Set((0..<12).map { row in let y = line * 24 + 12 + row; return now[y] == is_[y] ? 0 : now[y] == was[y] ? 1 : 2 }).count == 1 })
        (done, parts) = (top, parts + 1)
        image = page.part(new, bitrate: 400_000).image
    }
    check(image === new && parts > 4)

    _ = page.whole(old)
    _ = page.start(new, bitrate: 400_000, coarse: false)
    check(!page.waits(at: 5))
    page.touch([CGRect(x: 40, y: 590, width: 8, height: 1)])
    check(page.waits(at: 5))
    let line = rows(page.small(typed, at: 5)), want = rows(typed) // Its whole line, and nothing else that's still to come.
    check((588..<600).allSatisfy { line[$0] == want[$0] } && line[540] == was[540] && line[612] == was[612] && page.open)
    page.touch([CGRect(x: 40, y: 590, width: 8, height: 1)])
    check(!page.waits(at: 5.05) && page.waits(at: 5.2)) // A spinner leaves room for the page.
    check(page.whole(typed) === typed && !page.open && !page.waits(at: 9)) // A movement ends it.

    // Lines that went ahead stay, also where a part's end covers the rest of an old line, 6 rows higher here.
    let ahead = stride(from: 180, to: 600, by: 48)
    _ = page.whole(screen(1, up: 6))
    _ = page.start(new, bitrate: 400_000, coarse: false)
    page.touch([CGRect(x: 40, y: 700, width: 8, height: 9)]) // Below the picture.
    check(!page.waits(at: 5))
    page.touch(ahead.map { CGRect(x: 40, y: $0 + 2, width: 8, height: 1) })
    _ = page.small(new, at: 5)
    let withPart = ahead.map { $0 + 24 } // Those come too soon after the others, so they go with the next part.
    page.touch(withPart.map { CGRect(x: 40, y: $0, width: 8, height: 12) })
    check(!page.waits(at: 5.05))
    image = page.part(new, bitrate: 400_000).image
    while page.open {
        let now = rows(image)
        check((ahead + withPart).allSatisfy { now[$0..<$0 + 12] == is_[$0..<$0 + 12] })
        image = page.part(new, bitrate: 400_000).image
    }

    var movement = Movement()
    let size = CGSize(width: 320, height: 640), all = [CGRect(origin: .zero, size: size)]
    movement.changed(all, of: size, waiting: false, typing: false, at: 1)
    check(movement.page(sinceInput: 9, at: 1) && !movement.page(sinceInput: 0.1, at: 1))
    movement.changed(all, of: size, waiting: true, typing: false, at: 1.02)
    check(!movement.page(sinceInput: 9, at: 1.02))
    movement.changed(all, of: size, waiting: false, typing: false, at: 1.2)
    check(movement.page(sinceInput: 9, at: 1.2))
    check(movement.part(bitrate: 15_800_000, at: 1.2) == 1 && !movement.again(at: 1.25) && movement.again(at: 1.35))
    do { // After a sharp page, all its parts are drawn like a movement.
        var next = movement
        next.repeated(45_000)
        check(next.sharp && next.part(bitrate: 15_800_000, at: 2) == 30 && next.part(bitrate: 15_800_000, at: 2.1) == 30)
    }
    check(movement.part(bitrate: 4_400_000, at: 1.2) == 30 && !movement.again(at: 1.25) && movement.again(at: 1.35))
    do { // The first letter after it doesn't bring its sharpness.
        var typed = movement
        typed.changed(all, of: size, waiting: false, typing: false, at: 1.25)
        _ = typed.part(bitrate: 4_400_000, at: 1.25)
        typed.changed([CGRect(x: 9, y: 9, width: 4, height: 9)], of: size, waiting: false, typing: true, at: 1.3)
        check(typed.next(new: true, sinceInput: 9, sinceKey: 9, bitrate: 4_400_000, at: 1.3).finest == 28)
    }
    do { // After a loss on a slower link, a step the encoder leaves out goes again at once, but not before a letter.
        var lost = Movement()
        func step(_ now: Double) -> Int { lost.next(new: false, sinceInput: 9, sinceKey: 9, bitrate: 4_400_000, at: now).finest }
        lost.changed(all, of: size, waiting: false, typing: false, at: 1)
        _ = step(1)
        lost.sharpen(at: 1, lost: true)
        check(!lost.again(at: 1.05) && lost.again(at: 1.11) && step(1.11) == 40)
        lost.left()
        check(lost.again(at: 1.12) && step(1.12) == 40 && !lost.again(at: 1.2))
        lost.changed([CGRect(x: 9, y: 9, width: 20, height: 30)], of: size, waiting: false, typing: true, at: 1.125)
        lost.left()
        check(!lost.again(at: 1.24) && lost.next(new: true, sinceInput: 9, sinceKey: 9, bitrate: 4_400_000, at: 1.13).finest == 40)
        for _ in 0..<12 { // Nearly empty before the first large one: the encoder is still paying for the answer.
            _ = step(3)
            lost.repeated(100)
        }
        check(lost.again(at: 4))
        for _ in 0..<40 { // For as long as it helps.
            _ = step(3)
            lost.repeated(20_000)
        }
        for count in 1...6 { // Up to five small ones came before the next large one.
            check(lost.again(at: 4) && step(3) == 10)
            lost.repeated(3_000)
            check(lost.again(at: 4) == (count < 6))
        }
    }
    // Ten seconds of typing after a loss right behind a new page: it still gets sharp, and the letters too. On a long way a letter
    // is always under way, so no repeat ever goes.
    for (every, goes, bitrate) in [(0.13, true, 4_400_000), (0.35, true, 4_400_000), (0.13, false, 4_400_000), (0.13, false, 15_800_000)] {
        var typed = Movement(), now = 1.0, limits = [Int](), left = 0.0
        typed.changed(all, of: size, waiting: false, typing: true, at: now)
        _ = typed.next(new: true, sinceInput: 9, sinceKey: 9, bitrate: bitrate, at: now)
        typed.sharpen(at: now, lost: true)
        while now < 11 {
            now += 1.0 / 30
            left -= 1.0 / 30
            if left <= 0 {
                left = every
                typed.changed([CGRect(x: 9, y: 9, width: 4, height: 9)], of: size, waiting: false, typing: true, at: now)
                limits.append(typed.next(new: true, sinceInput: 9, sinceKey: 9, bitrate: bitrate, at: now).finest)
            } else if goes && typed.again(at: now) {
                _ = typed.next(new: false, sinceInput: 9, sinceKey: 9, bitrate: bitrate, at: now)
                typed.repeated(typed.sharp ? 0 : limits.count < Int(5 / every) ? 40_000 : 2_000)
            }
        }
        check(limits[0] == (bitrate > 8_000_000 ? 30 : 40) && limits[Int(4 / every)] <= 13 && limits.last == 1)
    }
    do { // Typing right after a movement: a letter is as fine as the page, so that every step goes on from there until it's done.
        var typed = Movement(), drawn = 33, seen = [String]()
        func picture(_ limit: Int) -> Int { // The encoder gets at most 4 finer from one picture to the next.
            let was = drawn
            drawn = max(limit, 12, drawn - 4)
            typed.drawn(drawn, number: typed.sending(limit, whole: false))
            return was - drawn
        }
        typed.changed(all, of: size, waiting: false, typing: false, at: 1)
        _ = typed.next(new: true, sinceInput: 0.1, sinceKey: 9, bitrate: 15_800_000, at: 1)
        typed.drawn(drawn, number: typed.sending(30, whole: true))
        for i in 0..<16 {
            let now = 1.12 + Double(i) * 0.13
            typed.changed([CGRect(x: 9, y: 9, width: 4, height: 9)], of: size, waiting: false, typing: true, at: now)
            check(picture(typed.next(new: true, sinceInput: 9, sinceKey: 9, bitrate: 15_800_000, at: now).finest) == 0)
            guard typed.again(at: now + 0.02) else { continue }
            let finer = picture(typed.next(new: false, sinceInput: 9, sinceKey: 9, bitrate: 15_800_000, at: now + 0.02).finest)
            typed.repeated(finer > 0 ? 45_000 : 1_000)
            seen.append("\(drawn)")
        }
        check(seen == ["31", "29", "27", "25", "23", "21", "19", "17", "15", "13", "12", "12", "12", "12", "12"] && !typed.again(at: 9))
    }
    do { // The next picture can come before the encoder has given back the last one.
        var typed = Movement()
        func letter(_ now: Double) -> Int {
            typed.changed([CGRect(x: 9, y: 9, width: 4, height: 9)], of: size, waiting: false, typing: true, at: now)
            return typed.next(new: true, sinceInput: 0.1, sinceKey: 9, bitrate: 15_800_000, at: now).finest
        }
        typed.drawn(12, number: typed.sending(1, whole: true)) // A sharp page.
        typed.changed(all, of: size, waiting: false, typing: true, at: 1)
        let page = typed.sending(typed.next(new: true, sinceInput: 0.1, sinceKey: 9, bitrate: 15_800_000, at: 1).finest, whole: true)
        check(letter(1.01) == 30) // Not as finely as the page before.
        typed.drawn(33, number: page)
        check(letter(1.02) == 33 && typed.again(at: 1.12))
        let step = typed.sending(typed.next(new: false, sinceInput: 9, sinceKey: 9, bitrate: 15_800_000, at: 1.12).finest, whole: false)
        check(letter(1.13) == 31) // As finely as the step before it, so that the next one goes on from there.
        let last = typed.sending(31, whole: false)
        typed.drawn(33, number: step)
        check(letter(1.14) == 31)
        typed.drawn(32, number: last)
        check(letter(1.15) == 32)
    }
    do { // On a fast link one repeat goes between two letters, and the others once nobody types.
        var typed = Movement(), went = [Int]()
        for tick in 0..<60 { // 33 ms each.
            let now = 1 + Double(tick) / 30
            if tick == 0 { typed.changed(all, of: size, waiting: false, typing: false, at: now) }
            if tick % 4 == 0 && (4...16).contains(tick) { typed.changed([CGRect(x: 9, y: 9, width: 4, height: 9)], of: size, waiting: false, typing: true, at: now) }
            if tick % 4 == 0 && tick <= 16 { _ = typed.next(new: true, sinceInput: 0.1, sinceKey: 9, bitrate: 15_800_000, at: now) } else if typed.again(at: now) {
                _ = typed.next(new: false, sinceInput: 9, sinceKey: 9, bitrate: 15_800_000, at: now)
                typed.repeated(40_000)
                went.append(tick)
            }
        }
        check(went == [3, 5, 9, 13, 17] + Array(24...34))
    }
    for sinceInput in [0.1, 9] { // Whatever moves, nothing is owed to that page any more.
        var moved = movement
        moved.changed(all, of: size, waiting: false, typing: false, at: 1.3)
        moved.interrupts(at: 1.3)
        check(moved.next(new: true, sinceInput: sinceInput, sinceKey: 9, bitrate: 4_400_000, at: 1.3) == (30, true) && !moved.again(at: 9))
    }
    movement.changed(all, of: size, waiting: false, typing: false, at: 1.3)
    movement.interrupts(at: 1.2)
    check(!movement.page(sinceInput: 9, at: 1.3) && movement.next(new: true, sinceInput: 9, sinceKey: 9, bitrate: 5_000_000, at: 1.3) == (30, true))
}

// A stand-in for the encoder on a queue of its own, with limits of its own instead of the real 5 and 2 s. It takes `create` to be
// made, and its picture number `hangs` never comes back: neither the call, with all that follow, nor only the answer. It has to
// be noticed, and not before `noticed` seconds. How soon after that depends on how busy the machine is, so what does come back
// has 5 s, and when all of it does, the check watches for longer than that.
for (create, hangs, call, noticed, what) in [
    (0.01, 1, true, 1, "call and answer, picture 1,"), (0.01, 1, false, 1, "answer, picture 1,"),
    (0.01, 4, true, 1.1, "call and answer, picture 4,"),
    (0.2, 0, true, nil, ""), // It takes a while until there is one, but then it works.
    (9, 0, true, 0.5, "creation, picture 0,") // There never is one.
] as [(Double, Int, Bool, Double?, String)] {
    let late = DispatchSemaphore(value: 0), begun = CACurrentMediaTime()
    nonisolated(unsafe) var said = ""
    let stuck = Stuck(every: 0.01) { said = $0; late.signal() }
    DispatchQueue(label: "encoder").async {
        let made = stuck.out("creation", within: create < 9 ? 5 : 0.5)
        Thread.sleep(forTimeInterval: create)
        stuck.back("creation", made)
        for i in 1...6 {
            let number = stuck.out("call", "answer", within: i == hangs ? 1 : 5)
            if i == hangs && call { Thread.sleep(forTimeInterval: 9) }
            if i != hangs { DispatchQueue.global().async { stuck.back("answer", number) } }
            stuck.back("call", number)
            Thread.sleep(forTimeInterval: 0.03)
        }
    }
    let seen = late.wait(timeout: .now() + (noticed == nil ? 6 : 8)) == .success ? CACurrentMediaTime() - begun : nil
    check(noticed.map { (seen ?? 0) >= $0 } ?? (seen == nil))
    check(said.hasPrefix(what) && (create < 9 || said.hasSuffix("made in 0 ms")))
    check(late.wait(timeout: .now() + 0.05) == .timedOut) // Only once.
    stuck.stop()
}

for interleaved in [false, true] {
    let format = AVAudioFormat(commonFormat: .pcmFormatFloat32, sampleRate: 48_000, channels: 2, interleaved: interleaved)!
    let pcm = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: 3)!
    pcm.frameLength = 3
    let buffers = UnsafeMutableAudioBufferListPointer(pcm.mutableAudioBufferList)
    let stereo: [Float] = [0, 1, -0.25, 0.25, -1, 0]
    for i in stereo.indices {
        buffers[i % buffers.count].mData!.assumingMemoryBound(to: Float.self)[i / buffers.count] = stereo[i]
    }
    var received = [Float]()
    try sendStereo(buffers, frames: 3) { received = Array(UnsafeBufferPointer(start: $0, count: 6)) }
    check(received == stereo)
    do {
        try sendStereo(buffers, frames: 4) { _ in check(false) }
        check(false)
    } catch CocoaError.fileReadCorruptFile {}
}

// A fake event tap exercises host mapping without Accessibility or real input.
do {
    var posted = [CGEvent]()
    let host = HostInput(CGRect(x: -100, y: 10, width: 100, height: 50)) { posted.append($0) }
    check(host.apply(3, 42, 1, 0) == 1)
    check(host.apply(2, 0, 0, 257) == 3)
    check(host.apply(1, .max, .max, 0) == 3)
    check(posted.last?.type == .leftMouseDragged && posted.last?.location == CGPoint(x: -1, y: 59))
    check(posted.last!.flags.contains(.maskShift))
    check(posted.last!.getIntegerValueField(.mouseEventDeltaX) == 99)
    check(posted.last!.getIntegerValueField(.mouseEventDeltaY) == 49)
    check(host.apply(5, 0, 0, 0) == 0)
    check(posted.suffix(2).map(\.type) == [.leftMouseUp, .flagsChanged])
    check(!posted.last!.flags.contains(.maskShift))
    check(host.apply(5, 0, 0, 0) == 0 && posted.count == 5)
    check(host.apply(6, 44, 1, 0) == 0)
    check(posted.last!.flags.contains([.maskCommand, .maskShift]))
    check(posted.last!.getIntegerValueField(.keyboardEventKeycode) == 6)
    check(host.apply(3, 29, 1, 0) == 1)
    for key: UInt16 in [46, 47] {
        check(host.apply(6, key, 0, 0) == 1)
        check(posted.suffix(2).allSatisfy { $0.flags.contains(.maskCommand) && !$0.flags.contains(.maskControl) })
    }
    check(host.apply(3, 30, 1, 0) == 1 && posted.last!.flags.contains(.maskControl))
    check(host.apply(5, 0, 0, 0) == 0)
    // Beside a phone's part, half a pixel is enough to reach another window.
    host.sees(CGRect(x: 40.5, y: 0, width: 30, height: 50))
    for (at, x) in [(UInt16(0), -59.5), (26_800, -59.5), (30_000, -100 + 30_000 * 99.0 / 65535), (.max, -29.51)] {
        check(host.apply(1, at, 0, 0) == 0 && abs(posted.last!.location.x - x) < 0.001)
    }
    host.sees(nil)
    // Keys that can scroll announce a movement for as long as they're held. Letters, text and the wheel don't.
    for (inputs, expected) in [
        ([(4, 0, 0, 0)], "never"), ([(3, 30, 1, 0), (3, 30, 0, 0), (3, 57, 0, 2)], "never"),
        ([(3, 109, 1, 0), (3, 30, 1, 0)], "held"), ([(3, 109, 1, 0), (3, 109, 0, 0)], "now"), ([(3, 57, 1, 0), (5, 0, 0, 0)], "now")
    ] as [([(UInt32, UInt16, UInt16, UInt16)], String)] {
        let host = HostInput(CGRect(x: 0, y: 0, width: 100, height: 50)) { _ in }
        for i in inputs { _ = host.apply(i.0, i.1, i.2, i.3) }
        let last = host.paged.load(ordering: .relaxed)
        check((last == 0 ? "never" : last == .infinity ? "held" : "now") == expected)
        _ = host.apply(5, 0, 0, 0)
        check(host.paged.load(ordering: .relaxed) < .infinity)
    }
    // Characters arrive as text in one event each, not as a shortcut, and the modifier is held again afterwards.
    for (low, high, text) in [(0xf1, 2, "ñ"), (0xf600, 3, "😀")] as [(UInt16, UInt16, String)] {
        check(host.apply(3, 42, 1, 0) == 1)
        posted = []
        check(host.apply(3, low, 0, high) == 1)
        check(posted.map(\.type) == [.flagsChanged, .keyDown, .keyUp, .flagsChanged])
        check(posted.map { $0.flags.contains(.maskShift) } == [false, false, false, true])
        var units = [UniChar](repeating: 0, count: 4), n = 0
        posted[1].keyboardGetUnicodeString(maxStringLength: 4, actualStringLength: &n, unicodeString: &units)
        check(String(decoding: units.prefix(n), as: UTF16.self) == text)
        check(host.apply(3, 42, 0, 0) == 0)
    }
    posted = []
    for (low, high) in [(27, 2), (0xd800, 2), (0, 19)] as [(UInt16, UInt16)] { check(host.apply(3, low, 0, high) == 0) }
    check(posted.isEmpty) // Escape, half a character and a number beyond Unicode.
    for edge: UInt16 in [0, .max] {
        for _ in 0..<2 { check(host.apply(1, edge, edge, 0) == 0) }
        let move = posted.last!
        check(move.type == .mouseMoved && move.location == posted[posted.count - 2].location)
        check(move.getIntegerValueField(.mouseEventDeltaX) == (edge == 0 ? -1 : 1))
        check(move.getIntegerValueField(.mouseEventDeltaY) == (edge == 0 ? -1 : 1))
    }
    // At the Dock's edge the pointer stays through small moves, is pushed five times, and then goes where it was moved to. A
    // real move, a corner, a click or the end stops that. Positions are in 1/65535 of 100 x 50 points.
    typealias Input = (kind: UInt32, x: UInt16, y: UInt16, c: UInt16)
    for (dock, moves, count, end) in [
        (nil, [(1, 32768, .max, 0)], 6, (-50.5, 59)),
        ("bottom", [(1, 32768, .max, 0), (1, 34754, .max, 0)], 7, (-47.5, 59)), // 3 points to the side
        ("bottom", [(1, 32768, .max, 0), (1, 32768, 62861, 0)], 7, (-50.5, 57)), // 2 points up
        ("bottom", [(1, 32768, .max, 0), (1, 46000, .max, 0)], 7, (-30.5, 59)),
        ("bottom", [(1, 64000, .max, 0), (1, .max, .max, 0)], 2, (-1, 59)), // 2 points into the corner
        ("bottom", [(1, 32768, .max, 0), (2, 32768, .max, 257)], 2, (-50.5, 59)),
        ("bottom", [(1, 32768, .max, 0), (5, 0, 0, 0)], 1, (-50.5, 59)),
        ("bottom", [(1, 32768, 0, 0)], 1, (-50.5, 10)), // the menu bar
        ("bottom", [(1, .max, 32768, 0)], 1, (-1, 34.5)), // a scroll bar
        ("left", [(1, 32768, .max, 0)], 1, (-50.5, 59)),
        ("left", [(1, 0, 32768, 0)], 6, (-100, 34.5)),
        ("right", [(1, .max, 32768, 0)], 6, (-1, 34.5))
    ] as [(String?, [Input], Int, (Double, Double))] {
        var seen = [CGEvent]()
        let came = DispatchSemaphore(value: 0)
        let host = HostInput(CGRect(x: -100, y: 10, width: 100, height: 50)) { seen.append($0); came.signal() }
        host.dock = { dock }
        for m in moves { _ = host.apply(m.kind, m.x, m.y, m.c) }
        // A busy Mac pushes later. Wait for what has to come, and then a while for what must not.
        for _ in 0..<count { _ = came.wait(timeout: .now() + 5) }
        Thread.sleep(forTimeInterval: 0.7)
        _ = host.apply(5, 0, 0, 0)
        seen.removeAll { $0.type == .leftMouseUp }
        check(seen.count == count)
        check(abs(seen.last!.location.x - end.0) < 0.1 && abs(seen.last!.location.y - end.1) < 0.1)
        if count > 5 { // Pushed outwards in place
            let field: CGEventField = dock == "left" || dock == "right" ? .mouseEventDeltaX : .mouseEventDeltaY
            check(seen[count == 6 ? 5 : 3].getIntegerValueField(field) == (dock == "left" ? -1 : 1))
        }
    }
    for i in 1...2 {
        check(host.apply(2, 3, 4, 259) == 3)
        check(host.apply(2, 3, 4, 3) == 0)
        check(posted.last!.type == .rightMouseUp && posted.last!.getIntegerValueField(.mouseEventClickState) == i)
    }
}

for address in ["Studio", "display-1.example.", "a.b.c"] { check(validAddress(address)) }
for address in ["", ".abc", "a..b", "-abc", "abc-", "a\0b", "a b", "192.0.2.4", "::1",
                "localhost:4000", String(repeating: "a", count: 64)] { check(!validAddress(address)) }

let token = "studio/Ab1/100.64.0.7"
let longName = String(repeating: "w", count: 63)
let other = "\(longName)/Z9/fd7a:115c:a1e0::2"
check(Candidate.snapshot("")?.isEmpty == true)
check(Candidate.snapshot(token)?.first?.token == token)
check(Candidate.snapshot(token + "/phone").map { $0[0].phone && $0[0].token == token } == true)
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

do {
    let vault = Memory()
    let grants = Data(#"{"devices":[{"name":"peer","node":"n1","ip":"100.70.0.1","certificate":[1,2]},{"name":"peer","node":"n2","ip":"100.70.0.2","certificate":[0,255]}]}"#.utf8)
    vault.items = ["host-grants": grants, "host-identity": Data([9])]
    check(try vault.pairings().isEmpty)
    vault.refuse = true
    check((try? vault.revoke("n1")) == nil && vault.items["host-grants"] == grants)
    vault.refuse = false
    check(try vault.revoke("n1").map(\.node) == ["n2"])
    let saved = try Allowed.read(vault.items["host-grants"])
    check(saved.count == 1 && saved[0].name == "peer" && saved[0].ip == "100.70.0.2" && saved[0].certificate == [0,255])
    check(try vault.revoke("n1").count == 1 && vault.items["host-identity"] == Data([9]))
    vault.items["host-grants"] = Data()
    check((try? vault.revoke("n2")) == nil && vault.items["host-grants"] == Data())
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
var sheet = Settled()
check(!sheet.takes(1e9)) // Nobody has seen it yet.
sheet.front = 100
check([99, 100, 100.49, 100.5].map { sheet.takes($0) } == [false, false, false, true])
func press(_ at: Double, _ key: UInt16? = nil, held: Bool = false, clicks: Int = 1) -> NSEvent {
    guard let key else {
        return NSEvent.mouseEvent(with: .leftMouseDown, location: .zero, modifierFlags: [], timestamp: at, windowNumber: 0, context: nil,
                                  eventNumber: 0, clickCount: clicks, pressure: 1)!
    }
    return NSEvent.keyEvent(with: .keyDown, location: .zero, modifierFlags: [], timestamp: at, windowNumber: 0, context: nil,
                            characters: "", charactersIgnoringModifiers: "", isARepeat: held, keyCode: key)!
}
// A double click on Try Again, and the digits come between its two clicks.
check(sheet.takes(press(101)))
sheet.front = 101.1
check([nil, 36, 49, 76].allSatisfy { !sheet.takes(press(101.3, $0)) && sheet.takes(press(101.7, $0)) })
// Double clicks may be set to 0.8 s. A second click after 0.6 s is still one, a single click then is not.
for (after, clicks, ok) in [(0.6, 2, false), (0.6, 1, true), (0.81, 2, true)] {
    check(sheet.takes(press(101.1 + after, clicks: clicks), double: 0.8) == ok)
}
check(!sheet.takes(press(101.3, clicks: 2), double: 0.2)) // Set faster, the half second stays.
check(!sheet.takes(press(105, 36, held: true)) && sheet.takes(press(101.2, 53))) // Escape always cancels.
sheet.again()
check(!sheet.takes(press(ProcessInfo.processInfo.systemUptime)) && !sheet.now)
sheet.front -= 0.5
check(sheet.now)
for (outcome, suffix) in [(Outcome(kind: .you, at: ended, duration: 2520, drops: 1), " · 42 min · 1 drop recovered"),
                          (Outcome(kind: .failed, at: ended, duration: 2520), " · after 42 min"),
                          (Outcome(kind: .stopped, at: ended, duration: 38), " · after 38 s · stopped by you"),
                          (Outcome(kind: .ended, at: ended, reason: "pairing removed or changed"), "")] {
    check(outcome.detail().hasSuffix(suffix) && outcome.detail().hasPrefix(outcome.kind == .ended ? " · pairing" : " · "))
}

let endings: [(UInt32, Bool, Outcome.Kind)] = [(13, false, .inUse), (13, true, .inUse),
                                              (17, false, .ended), (17, true, .ended),
                                              (3, true, .inUse), (2, true, .failed), (11, true, .failed)]
for (code, retry, expected) in endings {
    check(Outcome.disconnected(code, retrying: retry) == expected)
}
var quality = Quality()
for (rtt, loss, time, band) in [(20, 0.0, 0.0, 0), (150, 0, 1, nil), (60, 0, 2, nil), (60, 0.02, 4.9, nil), (60, 0, 5, 1),
                                (10, 0.06, 5.5, nil), (10, 0, 6, nil), (10, 0, 9, 0)] {
    check(quality.update(rtt: rtt, loss: loss, at: time) == band)
}
do { // The way in the title bar: the name that is verified always comes first, and the last one stays readable.
    let font = NSFont.titleBarFont(ofSize: 0), long = String(repeating: "m", count: 63)
    check(shortPath(["studio"], 10, font) == "studio" && shortPath(["studio", "macbook"], 400, font) == "studio › macbook")
    check(shortPath(["studio", "macbook", "den"], 120, font) == "studio › … › den")
    check(shortPath(["studio", long, "den"], 300, font) == "studio › … › den")
    check(shortPath(["studio", "macbook", "den"], ("studio … den" as NSString).size(withAttributes: [.font: font]).width + 1, font) == "studio … den" && shortPath(["studio", "den"], 60, font).hasSuffix(" › den"))
    let first = shortPath([long, "den"], 200, font), last = shortPath(["studio", long], 200, font)
    check(first.hasPrefix("mm") && first.hasSuffix(" › den") && first.contains("…") && last.hasPrefix("studio › mm") && last.contains("…"))
    for text in [first, last] { check((text as NSString).size(withAttributes: [.font: font]).width <= 200) }
}
check([0, 1, 2, 3, 4, 11, 12].map(Status.init) == [.ready, .unknown, .silent, .busy(pairing: false), .refused,
                                                   .busy(pairing: true), .offline])
for (failure, code, phone, expected) in [(2, 12, true, true), (2, 2, false, true), (2, 2, true, false), (2, 0, false, true),
                                         (2, 3, false, true), (11, 0, false, true), (11, 2, false, false), (14, 0, false, true),
                                         (14, 3, false, false), (8, 2, false, false), (2, 0, true, true), (2, 11, false, true),
                                         (8, 0, false, false)] as [(UInt32, UInt32, Bool, Bool)] {
    check(outdated(failure, by: code, phone: phone) == expected)
}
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

    for (source, allowed) in [("chrome-extension://abc/popup.html", false), ("ChRoMe-ExTeNsIoN:", false),
                              ("", false), ("https://example.org/", true)] {
        let item = NSPasteboardItem()
        check(item.setString("sample", forType: .string))
        check(item.setString(source, forType: .init("org.chromium.source-url")))
        board.clearContents()
        check(board.writeObjects([item]))
        sent.removeAll()
        check(clipboard.poll(record) && sent == (allowed ? [Data("sample".utf8)] : []))
    }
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
input.mouse(.mouseMoved, button: 0, at: CGPoint(x: 0.5, y: 150.5), in: rect)
input.mouse(.mouseMoved, button: 0, at: CGPoint(x: 1599, y: 1049), in: rect)
check(events == [[1,0,65535,0], [1,65535,0,0]])
events.removeAll()
input.mouse(.mouseMoved, button: 0, at: CGPoint(x: 800, y: 140), in: rect)
input.mouse(.mouseMoved, button: 0, at: CGPoint(x: 800, y: 100), in: rect)
input.mouse(.mouseExited, button: 0, at: .zero, in: rect)
check(events == [[1,32768,65535,0]])
input.mouse(.mouseMoved, button: 0, at: CGPoint(x: 800, y: 600), in: rect)
input.mouse(.mouseExited, button: 0, at: CGPoint(x: -1, y: 1051), in: rect)
check(events.count == 3 && events.last == [1,0,0,0])
events.removeAll()
input.mouse(.rightMouseDown, button: 1, at: CGPoint(x: 800, y: 600), in: rect)
input.mouse(.mouseExited, button: 0, at: .zero, in: rect)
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
    // A phone gets what was typed, and keeps its own keys and shortcuts.
    var sent = [[Int32]]()
    let phone = Input(phone: true) { sent.append([Int32($0), $1, $2, $3]) }
    check(phone.writes(41, []) && phone.writes(14, [.option, .shift]) && !input.writes(41, []))
    for (code, flags) in [(36, []), (51, []), (123, .shift), (8, .command), (0, .control)] as [(UInt16, NSEvent.ModifierFlags)] {
        check(!phone.writes(code, flags))
    }
    phone.type("ñ😀\r\u{f702}")
    check(sent == [[3,0xf1,0,2], [3,0xf600,0,3]])
    check(phone.key(.keyDown, 36, [], repeatKey: false) && sent.last == [3,28,1,0])
    phone.release()

    // AppKit's part of accents and input methods, played by hand. What does the phone get?
    let screen = Screen(frame: .zero)
    screen.input = phone
    check(screen.inputContext == nil)
    func press(_ code: UInt16, _ flags: NSEvent.ModifierFlags = [], appKit: ((Screen) -> Void)? = nil) {
        for type in [NSEvent.EventType.keyDown, .keyUp] {
            let event = NSEvent.keyEvent(with: type, location: .zero, modifierFlags: flags, timestamp: 0, windowNumber: 0,
                                         context: nil, characters: "", charactersIgnoringModifiers: "", isARepeat: false, keyCode: code)!
            check(screen.press(event) { _ in appKit!(screen) })
        }
    }
    let none = NSRange(location: NSNotFound, length: 0)
    func accent() { press(14, .option) { $0.setMarkedText("´", selectedRange: none, replacementRange: none) } }
    sent = []
    accent() // Backspace takes only the accent away, the next one is the phone's.
    press(51) { $0.setMarkedText("", selectedRange: none, replacementRange: none) }
    check(sent.isEmpty)
    press(51)
    check(sent == [[3,14,1,0], [3,14,0,0]])
    sent = []
    accent() // Return ends the accent first.
    press(36) { $0.insertText("´", replacementRange: none); $0.doCommand(by: #selector(NSResponder.insertNewline(_:))) }
    check(sent == [[3,0xb4,0,2], [3,28,1,0], [3,28,0,0]])
    sent = []
    press(40) { $0.setMarkedText("か", selectedRange: none, replacementRange: none) }
    press(36) { $0.insertText("か", replacementRange: none) } // An input method keeps the Return that confirms.
    check(sent == [[3,0x304b,0,2]])

    // A dictated text goes out in parts, and what follows waits for its end.
    sent = []
    phone.type(String(repeating: "a", count: 200))
    for x in 100..<200 { phone.mouse(.mouseMoved, button: 0, at: CGPoint(x: x, y: 600), in: rect) }
    press(36)
    check(sent.count == 8)
    let limit = Date() + 10
    while sent.count < 203 && Date() < limit { RunLoop.main.run(until: Date() + 0.05) }
    check(sent == Array(repeating: [3,97,0,2], count: 200) + [[1,8151,32768,0], [3,28,1,0], [3,28,0,0]])
}

// "Open apps" stays on the Mac only where the desktop offers it, and nothing reaches the desktop while it's open.
events.removeAll()
key(.keyDown, 31, [.command,.shift])
check(events.contains([3,24,1,0]))
input.apps = true
check(!input.key(.keyDown, 31, [.command,.shift], repeatKey: false))
key(.keyDown, 31, .command)
input.mouse(.leftMouseDown, button: 0, at: CGPoint(x: 800, y: 600), in: rect)
events.removeAll()
input.paused = true
check(events == [[5,0,0,0]])
check(!input.key(.keyDown, 8, .command, repeatKey: false) && !input.key(.keyUp, 31, [], repeatKey: false))
for type in [NSEvent.EventType.mouseMoved, .leftMouseDown, .leftMouseUp, .scrollWheel] {
    input.mouse(type, button: 0, at: CGPoint(x: 800, y: 600), in: rect, scroll: CGSize(width: 0, height: 1))
}
input.paused = false
input.mouse(.leftMouseUp, button: 0, at: CGPoint(x: 800, y: 600), in: rect)
check(events.count == 1)
key(.keyDown, 0)
check(events.last == [3,30,1,0])

// This Mac's own list, read as a viewer reads it. A title that is too long is cut to what one byte can count.
do {
    var list = HostApps.List(monitors: 2, seen: 1, names: [4: "Notes", 300: "Photos", 7: "Not open"])
    list.rows = [.init(id: 9, program: 300, monitor: 0, flags: HostApps.List.active, title: "Coast"),
                 .init(id: 65535, program: 4, monitor: 1, flags: HostApps.List.elsewhere, title: String(repeating: "ñ", count: 200))]
    var shown = AppList()
    shown.read(1, list.data)
    check(shown.rows.map(\.key) == [-2, 9, -258, 65535] && shown.rows.map(\.active) == [false, true, false, false])
    check(shown.rows[1].program == .init(id: 300, name: "Photos") && shown.rows[3].title == String(repeating: "ñ", count: 120))
    list.rows = (0..<300).map { .init(id: $0, program: 4, monitor: 0, flags: 0, title: "") }
    shown = AppList()
    shown.read(1, list.data)
    check(shown.rows.count == 201)

    // Two of one size and one hidden from screen sharing. Titles change between the two questions to macOS, and never may the
    // hidden one's be taken for another's.
    let frame = CGRect(x: 10, y: 40, width: 800, height: 600), wide = frame.insetBy(dx: -50, dy: 0)
    func place(_ name: String, hidden: Bool = false, _ at: CGRect? = nil) -> HostApps.Place {
        .init(pid: 5, name: name, frame: at ?? frame, hidden: hidden, visible: true)
    }
    let own = [place("Old"), place("Codes", hidden: true), place("Other")]
    for (titles, matches) in [(["Old", "Codes", "Other"], [.place(0), .unsure, .place(2)]), (["New", "Codes", "Other"], [.unsure, .unsure, .place(2)]),
                              (["Codes", "New", "Other"], [.unsure, .unsure, .place(2)]), (["Old", "Codes 2", "Other"], [.place(0), .unsure, .place(2)]),
                              (["New", "Codes 2", "Other"], [.unsure, .unsure, .place(2)])] as [([String], [HostApps.Match])] {
        check(HostApps.pair(titles.map { (frame.offsetBy(dx: 1, dy: 0), $0) }, own) == matches)
    }
    // The same title too, or the hidden one has just moved to where another was.
    check(HostApps.pair([(frame, "a"), (frame, "a")], [place("a"), place("a", hidden: true)]) == [.unsure, .unsure])
    check(HostApps.pair([(frame, "Codes 2")], [place("Old"), place("Codes", hidden: true, wide)]) == [.unsure])
    check(HostApps.pair([(frame, "New"), (wide, "b"), (wide, "c")], [place("Old"), place("b", wide)]) == [.place(0), .place(1), .none])

    // What the Window menu adds. Two windows can have one title.
    let menu = ["a", "a", "Codes", "b", "", "Codes 2"].enumerated().map { (title: $1, element: $0) }
    check(HostApps.others(menu, besides: ["a", "c"], [place("a")]).map(\.element) == [1, 2, 3, 5])
    check(HostApps.others(menu, besides: ["a"], [place("a"), place("b"), place("Codes", hidden: true)]).map(\.element) == [1, 3])
    let pages = ["Trip", "Trip 2", "Mail"].enumerated().map { (title: $1, element: $0) }
    check(HostApps.others(pages, besides: ["Trip 2", "Trip - Browser"], []).map(\.element) == [2])

    // A large monitor on the left, the shared one on the right.
    let left = CGRect(x: -2560, y: -200, width: 2560, height: 1440), right = CGRect(x: 0, y: 0, width: 1512, height: 982)
    check(HostApps.monitor(CGRect(x: -100, y: 100, width: 800, height: 600), [left, right]) == 1)
    check(HostApps.monitor(CGRect(x: 5000, y: 100, width: 800, height: 600), [left, right]) == nil)
    for (window, came) in [(CGRect(x: -2500, y: -100, width: 800, height: 600), CGRect(x: 60, y: 100, width: 800, height: 600)),
                           (CGRect(x: -700, y: 700, width: 700, height: 500), CGRect(x: 812, y: 482, width: 700, height: 500)),
                           (left, CGRect(x: 0, y: 40, width: 1512, height: 942))] {
        check(HostApps.fit(window, from: left, into: right) == came)
    }
    // A phone's shape in the corner above the Dock, larger for a window that can't be so narrow, never larger than the room.
    let room = CGRect(x: 0, y: 34, width: 1710, height: 993), phone = CGSize(width: 540, height: 882)
    for (least, place) in [(CGSize.zero, CGRect(x: 1170, y: 145, width: 540, height: 882)), (CGSize(width: 594, height: 400), CGRect(x: 1116, y: 56.8, width: 594, height: 970.2)),
                           (CGSize(width: 1080, height: 400), CGRect(x: 630, y: 34, width: 1080, height: 993))] {
        let corner = HostApps.corner(phone, least: least, in: room)
        check(abs(corner.minX - place.minX) + abs(corner.minY - place.minY) + abs(corner.width - place.width) + abs(corner.height - place.height) < 0.01)
    }
    // The same in the pixels of the pictures: even, and never beyond the screen's edge.
    let told = (width: 1920, height: 1242), whole = CGRect(x: 0, y: 0, width: 1710, height: 1107)
    for part in [CGRect(x: 1170, y: 145, width: 540, height: 882), CGRect(x: 1169.6, y: 224.7, width: 540.4, height: 882.3), CGRect(x: 0, y: 0, width: 1710, height: 1107)] {
        let cut = HostApps.cut(part, whole, of: told), scale = 1920.0 / 1710
        check(cut.width % 2 == 0 && cut.height % 2 == 0 && cut.x + cut.width <= told.width && cut.y + cut.height <= told.height)
        check(abs(cut.points.minX - part.minX) < 1.5 && abs(cut.points.maxY - part.maxY) < 2.5 && abs(Double(cut.width) - part.width * scale) <= 1)
    }
    let icon = HostApps.icon(URL(filePath: "/System/Library/CoreServices/Finder.app"))!
    check(icon.prefix(4) == Data([0x89, 0x50, 0x4e, 0x47]) && Array(icon[16..<24]) == [0, 0, 0, 96, 0, 0, 0, 96] && icon.count < 65000)
}

// Requests end with their viewer and its list, and nothing moves after the visit.
do {
    let left = CGRect(x: -2560, y: 0, width: 2560, height: 1440), right = CGRect(x: 0, y: 0, width: 1512, height: 982)
    let looks = Atomic(0), holds = Atomic(false), hold = DispatchSemaphore(value: 0), allowed = Atomic(true), wanted = Atomic(true)
    nonisolated(unsafe) var opened = [URL](), finish: ((pid_t?) -> Void)?
    let apps = HostApps(1, screens: {
        looks.add(1, ordering: .relaxed)
        if holds.load(ordering: .relaxed) { hold.wait() }
        return [(1, right), (2, left)]
    },
                        open: { opened.append($0); finish = $1 }, permitted: { allowed.load(ordering: .relaxed) })
    func ask(_ kind: UInt32, _ id: UInt32 = 0) -> Data? {
        nonisolated(unsafe) var answer: Data?
        apps.ask(kind, id, wanted: { wanted.load(ordering: .relaxed) }) { answer = $0 }
        apps.finish()
        return answer
    }
    let programs = [UInt8](ask(4)!), first = UInt32(programs[0]) << 8 | UInt32(programs[1])
    check(programs.count > 3 && ask(2, 9999) == Data([3]) && opened.isEmpty)
    // Disconnect or a closed list while the request still waits, and a locked Mac.
    wanted.store(false, ordering: .relaxed)
    check(ask(2, first) == Data([3]) && ask(1, 1) == Data([3]) && ask(0) == Data([1]) && opened.isEmpty)
    wanted.store(true, ordering: .relaxed)
    allowed.store(false, ordering: .relaxed)
    check(ask(2, first) == Data([3]) && ask(0) == Data([1]) && opened.isEmpty)
    check(ask(6) == Data([3]))
    allowed.store(true, ordering: .relaxed)
    check(ask(6) == Data([3])) // No window, so no key may go anywhere.
    // The Mac gets locked while the answer is prepared.
    for kind in [UInt32(3), 4] {
        let asked = Atomic(0), late = HostApps(1, permitted: { asked.add(1, ordering: .relaxed).newValue < (kind == 3 ? 5 : 2) })
        if kind == 3 { late.ask(4, 0) } // Asks twice, too.
        let done = DispatchSemaphore(value: 0)
        nonisolated(unsafe) var answer = Data([9])
        late.ask(kind, first) { answer = $0; done.signal() }
        done.wait()
        check(answer.isEmpty)
    }
    // The end of the session or the visit comes while a program still starts. Nobody looks for its window any more.
    for (n, end) in [UInt32(255), 253, 254].enumerated() {
        check(ask(2, first) == nil && opened.count == n + 1)
        apps.ask(end, 0)
        apps.finish()
        let before = looks.load(ordering: .relaxed)
        finish!(1)
        usleep(400_000)
        check((looks.load(ordering: .relaxed) == before) == (end != 254))
    }
    // Also in the middle of a search, and at once: every change asks this right before.
    let may = apps.lasts(apps.sessions.load(ordering: .relaxed)), before = looks.load(ordering: .relaxed)
    holds.store(true, ordering: .relaxed)
    let limit = Date() + 5
    while looks.load(ordering: .relaxed) == before && Date() < limit { usleep(1000) }
    check(looks.load(ordering: .relaxed) == before + 1)
    check(may())
    apps.ask(253, 0)
    check(!may())
    holds.store(false, ordering: .relaxed)
    hold.signal()
    usleep(400_000)
    check(looks.load(ordering: .relaxed) == before + 1)
    apps.ask(255, 0)
    apps.finish()
}

/// A message of protocol/src/apps.rs: three monitors, you see the middle one.
func message(_ names: [String], _ windows: [(id: UInt8, program: UInt8, monitor: UInt8, flags: UInt8, title: String)]? = nil) -> Data {
    var data = Data(windows == nil ? [] : [0, 3, 1, 0, UInt8(names.count)])
    func put(_ bytes: [UInt8], _ text: String) { data += bytes + [UInt8(text.utf8.count)] + Array(text.utf8) }
    for (id, name) in names.enumerated() { put([0, UInt8(id)], name) }
    for w in windows ?? [] { put([0, w.id, 0, w.program, w.monitor, w.flags], w.title) }
    return data
}
let names = ["Text Editor", "Photos", "Music", "Mail"]
let open = message(names, [(10, 0, 1, 4, "Trip notes.txt"), (13, 2, 2, 1, "Coast radio"), (11, 1, 0, 0, "North coast.jpg"),
                           (12, 3, 0, 8, "Canción"), (14, 3, 2, 3, ""), (15, 0, 1, 0, "To do")])
do {
    var list = AppList()
    list.starts = true
    check(list.chosen == nil && list.nothing == nil)
    list.search("coast") // Before the desktop has answered.
    list.read(1, open)
    check(list.rows.map(\.title) == ["Coast radio", "North coast.jpg"] && list.rows.map(\.beside) == ["Right", "Left"] && list.chosen == 0)
    check(list.rows[0].below == "Music · Minimized")
    for (text, found) in [("CANCION", ["Canción"]), ("ＣＯＡＳＴ photos", ["North coast.jpg"]), ("coast mail", []), ("mail", ["Canción", "Mail"])] {
        list.search(text)
        check(list.rows.map(\.title) == found)
    }
    check(list.rows[1].below == "Minimized" && list.rows[1].beside == "Other desktop" && list.marks("Mail").compactMap { $0 }.count == 1)
    list.search(" ")
    check(list.rows.map(\.title) == ["Here", "Trip notes.txt", "To do", "Left monitor", "North coast.jpg", "Canción",
                                     "Right monitor", "Coast radio", "Other desktop", "Mail"])
    check(list.rows.filter { $0.key < 0 }.map(\.monitors) == [[1], [0], [2], [2]] && list.rows.filter(\.alert).map(\.title) == ["Canción"])

    // Return alone brings what was used last somewhere else. If everything is here, not the window in use.
    check(list.chosen == 7 && list.rows[7].title == "Coast radio")
    for (windows, chosen) in [([(1, 0, 1, 4, "a"), (2, 0, 1, 0, "b"), (3, 0, 0, 2, "c")], "c"), ([(1, 0, 1, 4, "a"), (2, 0, 1, 0, "b")], "b"),
                              ([(1, 0, 1, 0, "a"), (2, 0, 1, 4, "b")], "a"), ([(1, 0, 1, 4, "a")], "a")]
        as [([(UInt8, UInt8, UInt8, UInt8, String)], String)] {
        var fresh = AppList()
        fresh.read(1, message(names, windows))
        check(fresh.rows[fresh.chosen!].title == chosen)
    }

    // Arrow keys go over the headings, and through the button below back to the top.
    var way = [Int?]()
    for step in [1, 1, 1, 1, 1, 1, 1, -1, -1, -1] { list.move(step); way.append(list.chosen) }
    check(way == [9, 10, 1, 2, 4, 5, 7, 5, 4, 2] && list.pick()! == (1, 15))

    // Nothing moves by itself, but a row follows its window. The next letter shows the rest.
    let later = message(names, [(16, 1, 1, 0, "New"), (11, 1, 1, 1, "South coast.jpg"), (14, 3, 2, 3, "")])
    let before = list.rows.map(\.key)
    list.read(1, later)
    check(list.rows.map(\.key) == before && list.rows[4].title == "South coast.jpg" && list.rows[1].title == "Trip notes.txt")
    list.search("")
    check(list.rows.map(\.title) == ["Here", "New", "South coast.jpg", "Other desktop", "Mail"])

    // A row waits for its own answer, says why it failed and can be tried again. Others don't have to wait.
    list.choose(1)
    list.choose(0) // A heading.
    check(list.chosen == 1 && list.pick()! == (1, 16) && list.pick() == nil)
    check(list.answer(1, 11, 0) == (false, nil) && list.answer(1, 16, 2) == (false, "Already closed"))
    list.read(1, later)
    check(list.rows[1].beside == "Already closed" && list.rows[1].failed && list.pick()! == (1, 16))
    list.choose(2)
    check(list.pick()! == (1, 11) && list.answer(1, 16, 0) == (false, nil) && list.answer(1, 11, 3) == (false, "Couldn’t move"))
    check(list.rows[2].beside == "Couldn’t move" && list.pick() != nil && list.answer(1, 11, 1) == (true, nil))
    check(list.answer(1, 11, 0) == (true, "Photos moved here"))
    list.choose(1) // It never got its answer. That doesn't block it for good.
    check(list.rows[1].waits && list.pick()! == (1, 16))

    // Typing on doesn't undo a request, even if the row is no longer there. But the row can be picked again.
    list.search("coast")
    check(list.pick()! == (1, 11) && list.pick() == nil)
    list.search("zz")
    check(list.answer(1, 11, 0) == (true, "Photos moved here") && list.answer(1, 11, 2) == (false, "Already closed"))
    list.search("coast")
    check(list.pick()! == (1, 11))

    // What isn't open can be started under the same name.
    list.search("calc")
    check(list.nothing == "No matches" && list.chosen == list.rows.count)
    list.turn()
    check(list.starting && list.query == "calc" && list.chosen == nil && list.nothing == nil)
    list.read(2, message(["Calculator", "Files"]))
    check(list.rows.map(\.title) == ["Calculator"] && list.pick()! == (2, 0) && list.pick() == nil && list.rows[0].beside == "Starting…")
    check(list.answer(1, 0, 0) == (false, nil) && list.answer(2, 0, 3) == (false, "Couldn’t start") && list.rows[0].beside == "Couldn’t start")
    check(list.pick()! == (2, 0) && list.answer(2, 0, 0) == (true, "Calculator started"))
    list.turn()
    check(!list.starting && list.query == "" && list.rows.count == 5)

    list.read(1, Data([1]))
    check(list.nothing == "The desktop is locked" && list.rows.isEmpty && !list.turns && list.chosen == nil)
    list.read(1, message(names, []))
    check(list.nothing == "No open apps" && list.turns)
}

do {
    // The real list, but its popover never comes on screen.
    final class Hidden: NSPopover {
        var works = true
        override var isShown: Bool { works }
        override func show(relativeTo rect: NSRect, of view: NSView, preferredEdge edge: NSRectEdge) {}
        override func close() {}
    }
    let screen = Screen(frame: NSRect(x: 0, y: 0, width: 800, height: 450))
    let window = NSWindow(contentRect: screen.frame, styleMask: .titled, backing: .buffered, defer: true)
    window.contentView = screen
    var sent = [[Int]](), said = [String]()
    let popover = Hidden()
    let apps = Apps(7, button: NSButton(), screen: screen, popover: popover, send: { sent.append([$0, $1]) }, say: { said.append($0) })
    apps.toggle()
    check(sent.isEmpty) // Not before the first picture.
    screen.input = Input { _, _, _, _ in }
    apps.toggle()
    check(screen.input!.paused && sent == [[5, 0]])
    apps.receive(1, open)
    let page = apps.page!
    func press(_ key: Selector) { check(page.control(page.field, textView: NSTextView(), doCommandBy: key)) }
    page.view.frame.size = page.preferredContentSize
    page.view.layoutSubtreeIfNeeded()
    // Every program on screen is asked for its icon once, and only that icon is taken.
    check(sent.dropFirst().sorted { $0[1] < $1[1] } == [[3, 0], [3, 1], [3, 2], [3, 3]] && page.table.selectedRow == 7)
    apps.receive(3, Data([0, 1]))
    apps.receive(3, Data([0, 9]))
    check(apps.icon(.init(id: 1, name: "Photos")) != nil && apps.icon(.init(id: 9, name: "Other")) == nil && sent.last == [3, 9])
    press(#selector(NSResponder.moveUp))
    press(#selector(NSResponder.moveUp))
    check(page.table.selectedRow == 4)
    press(#selector(NSResponder.insertNewline))
    check(sent.last == [1, 11] && apps.page != nil)
    apps.receive(4, Data([1, 0, 11, 0]))
    check(apps.page == nil && !screen.input!.paused && sent.last == [0, 0] && said == ["Photos moved here"])
    apps.receive(1, open) // Too late.
    check(apps.page == nil)

    // A double or triple click on a row: the answer comes before the last click, which then lands on the picture.
    var desktop = [UInt32]()
    screen.input = Input { kind, _, _, _ in desktop.append(kind) }
    func mouse(_ types: NSEvent.EventType...) {
        for type in types { screen.input!.mouse(type, button: 0, at: CGPoint(x: 9, y: 9), in: screen.bounds) }
    }
    func handling(_ click: Int) { // What AppKit calls the current event.
        NSApp.postEvent(NSEvent.mouseEvent(with: .leftMouseUp, location: .zero, modifierFlags: [], timestamp: 0, windowNumber: 0, context: nil,
                                           eventNumber: 0, clickCount: click, pressure: 0)!, atStart: true)
        _ = NSApp.nextEvent(matching: .leftMouseUp, until: nil, inMode: .default, dequeue: true)
    }
    for clicks in 1...2 {
        apps.toggle()
        apps.receive(1, open)
        for click in 1...clicks {
            screen.input!.noClicksUntil = 0 // Any click before was too long ago.
            handling(click)
            apps.page!.pick(byMouse: true)
        }
        handling(1)
        apps.receive(4, Data([1, 0, 13, 0]))
        desktop.removeAll()
        mouse(.leftMouseDown, .leftMouseUp, .mouseMoved)
        check(apps.page == nil && desktop == [1])
        screen.input!.noClicksUntil -= NSEvent.doubleClickInterval
        mouse(.leftMouseDown, .leftMouseUp)
        check(desktop == [1, 2, 2])
    }
    // Caps Lock pressed while the list is open: closing it tells the desktop, once, and only if it changed.
    let caps = NSEvent.modifierFlags.contains(.capsLock)
    var told = [[Int32]]()
    screen.input = Input { told.append([Int32($0), $1, $2, $3]) }
    for before in [caps, !caps] {
        screen.input!.syncCaps(before ? .capsLock : [])
        apps.toggle()
        told.removeAll()
        apps.toggle()
        check(told == (before == caps ? [] : [[3, 58, caps ? 1 : 0, 1]]))
    }
    // With the window in the Dock the list can't be shown. That cuts nothing off, and the next time it opens again.
    popover.works = false
    apps.toggle()
    check(apps.page == nil && !screen.input!.paused && sent.last == [0, 0])
    popover.works = true

    // Another app comes to the front: the list goes, and its titles with it.
    apps.toggle()
    NotificationCenter.default.post(name: NSApplication.didResignActiveNotification, object: NSApp)
    check(apps.page == nil && !screen.input!.paused)

    // Of many windows, the chosen one and its heading are on screen from the start.
    apps.toggle()
    apps.receive(1, message(names, (0..<60).map { (UInt8($0), 0, $0 < 59 ? 1 : 2, 0, "Window \($0)") }))
    let far = apps.page!.table, seen = far.enclosingScrollView!.documentVisibleRect
    check(far.selectedRow == 61 && [1, 60, 61].map { seen.contains(far.rect(ofRow: $0)) } == [false, true, true])
    apps.toggle()

    // Real keys, typed so fast that Return comes before anything else: it must see what was typed.
    apps.toggle()
    apps.receive(1, open)
    let typing = NSWindow(contentRect: screen.frame, styleMask: .borderless, backing: .buffered, defer: true)
    typing.contentView = apps.page!.view
    typing.makeFirstResponder(apps.page!.field)
    for (code, text) in [(6, "z"), (6, "z"), (36, "\r")] as [(UInt16, String)] {
        typing.firstResponder!.keyDown(with: NSEvent.keyEvent(with: .keyDown, location: .zero, modifierFlags: [], timestamp: 0, windowNumber: 0,
            context: nil, characters: text, charactersIgnoringModifiers: text, isARepeat: false, keyCode: code)!)
    }
    check(apps.page!.list.query == "zz" && apps.page!.list.starting && sent.last == [4, 0])
    apps.receive(0, Data())
    check(apps.page == nil && said.last == "Open Apps isn’t available right now")
    weak var titles: AppsPage?
    autoreleasepool {
        apps.toggle()
        apps.receive(1, open)
        titles = apps.page
        apps.toggle()
    }
    let limit = Date() + 5
    while titles != nil && Date() < limit { RunLoop.main.run(until: Date() + 0.05) }
    check(titles == nil && !screen.input!.paused && sent.last == [0, 0]) // They're gone with the list.
}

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
        let limit = Date() + (stopped ? 0.1 : 5) // Wait for what has to come, and a while for what must not.
        while !changed && Date() < limit { RunLoop.main.run(until: Date() + 0.05) }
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

    // The times between pictures, and whether the last one belongs to a film.
    func every(_ gap: Double, _ seconds: Double) -> [Double] { Array(repeating: gap, count: Int(seconds / gap)) }
    let film = every(1.0 / 24, 3), letters = every(0.125, 1.5)
    for (gaps, plays) in [(every(1.0 / 60, 1), false), (film, true), (every(1.0 / 60, 2), true), (every(0.125, 30), false),
                          (film + [2], true), (film + [1, 1], false), (film + letters, false), (letters + film, true)] {
        var q = Queue(), now = 5.0, last = false
        for gap in gaps { now += gap; q.reset(); last = q.plays(now) }
        check(last == plays)
    }
    for fps in [24, 30, 60] {
        var q = Queue(), last = -1, lastTick = 0, next = 0
        for tick in 0..<1200 {
            let now = Double(tick) / 60
            if next * 60 <= tick * fps {
                q.append(next, at: Double(next) / Double(fps))
                next += 1
            }
            let before = q.delay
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
            check(q.count == 20 && q.latest == next + 2)
        }
        // Missing playout tapers the hold. Input during the same gap still exits.
        let missing = goal(7, 0, 0.14, 0.01)
        check(missing == 0 && goal(10, 0, 0.14, 0.01) == nil)
        for tick in 0..<30 {
            let now = 20 + Double(tick) / 60, before = q.delay
            q.append(next + 3 + tick, at: now)
            _ = q.due(at: now, target: missing!)
            check(q.delay < before && before - q.delay <= 0.000334)
        }
        let reduced = q.delay
        _ = q.due(at: 20.5, target: 0.3)
        check(q.delay > reduced && q.delay - reduced <= 0.001001)
        let held = q.delay
        _ = q.due(at: 21, target: 0)
        check(q.delay == held)
        q.append(next + 33, at: 21.5)
        _ = q.due(at: 21.5, target: 0)
        check(q.delay < held && held - q.delay <= 0.001001)
        check(q.next == 21.5 + q.delay)
        let kept = q.delay
        q.activity = 6
        q.reset()
        check(q.count == 0 && q.latest == nil && goal(q.activity, 0.06, 0.14, 0.01)! > 0)
        for (target, input, delay) in [(0.3, 6.0, kept), (0.05, 6, 0.05), (0.3, 22, 0)] {
            q.activity = input
            q.begin(target: target)
            check(q.delay == delay)
        }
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
    stats.presented(0, receivedAt: 1.3, rested: true)
    check(stats.toScreen.count == 5 && stats.skipped == 1 && stats.rested == 1 && stats.late == 2)
    check(stats.gaps == 1 && stats.reordered == 1)
    check(stats.interval.percentiles == "33.3/100+/100+")
    check(stats.active.percentiles == "16.7/33.3/33.3" && stats.jitter.ms(95) == "16.6")
    check(stats.toScreen.ms(99) == "100+")
}

// The first row is the top one, and the colours are the desktop's own values, also the grey.
if let painter = Painter() {
    var pixels: CVPixelBuffer?
    check(CVPixelBufferCreate(nil, 8, 8, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
        [kCVPixelBufferIOSurfacePropertiesKey: [CFString: Any]()] as CFDictionary, &pixels) == kCVReturnSuccess)
    let buffer = pixels!
    check(CVPixelBufferLockBaseAddress(buffer, []) == kCVReturnSuccess)
    let quarters: [[UInt8]] = [[63, 102, 240], [173, 42, 26], [32, 240, 118], [126, 128, 128]]
    for plane in 0..<2 {
        let bytes = CVPixelBufferGetBaseAddressOfPlane(buffer, plane)!.assumingMemoryBound(to: UInt8.self)
        for y in 0..<8 >> plane {
            for x in 0..<8 {
                let color = quarters[y / (4 >> plane) * 2 + x / 4]
                bytes[y * CVPixelBufferGetBytesPerRowOfPlane(buffer, plane) + x] = color[plane == 0 ? 0 : 1 + x % 2]
            }
        }
    }
    CVPixelBufferUnlockBaseAddress(buffer, [])

    let layer = CAMetalLayer()
    layer.device = painter.queue.device
    layer.framebufferOnly = false
    layer.drawableSize = CGSize(width: 8, height: 8)
    let drawable = layer.nextDrawable()!
    let command = painter.queue.makeCommandBuffer()!
    check(painter.paint(buffer, on: drawable.texture, command))
    let descriptor = MTLTextureDescriptor.texture2DDescriptor(pixelFormat: .bgra8Unorm, width: 8, height: 8, mipmapped: false)
    descriptor.storageMode = .shared
    let target = painter.queue.device.makeTexture(descriptor: descriptor)!
    let blit = command.makeBlitCommandEncoder()!
    blit.copy(from: drawable.texture, to: target)
    blit.endEncoding()
    command.commit()
    command.waitUntilCompleted()
    check(command.status == .completed)
    var seen = [UInt8](repeating: 0, count: 256)
    target.getBytes(&seen, bytesPerRow: 32, from: MTLRegionMake2D(0, 0, 8, 8), mipmapLevel: 0)
    // Blue, green, red. Pixel 4 shows whether the colour sits on the left one of two columns.
    for (pixel, expected) in [(0, [0, 0, 255]), (4, [0, 255, 0]), (7, [0, 255, 0]), (56, [255, 0, 0]), (63, [128, 128, 128])] {
        check((0..<3).allSatisfy { abs(Int(seen[pixel * 4 + $0]) - expected[$0]) <= 1 })
    }
} else {
    print("No Metal device available. Skipping the drawing check.")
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
do { // The digits count only while the other device shows them, and only what somebody clicks on the newest page.
    let digits = Comparison()
    check(!digits.done && digits.confirm() && digits.done && !digits.confirm())
    digits.news()
    check(!digits.done && !digits.confirm())
    digits.shown(asks: false)
    check(!digits.confirm())
    digits.news()
    check(!digits.confirm() && !digits.done) // It asks again, but the window doesn't show that yet.
    digits.shown(asks: true)
    check(digits.confirm() && digits.done)
    for _ in 0..<4 { digits.news() } // It can't, it can, it can't, it can. The window shows one after the other.
    for asks in [false, true, false, true] {
        check(!digits.confirm() && !digits.done)
        digits.shown(asks: asks)
    }
    check(!digits.done && digits.confirm() && digits.done)
}
print("\(checks) checks passed")
