import AppKit
import Synchronization

// Physical Apple virtual key codes to Linux evdev. Zero leaves the key local.
private let evdev: [Int32] = [
     30, 31, 32, 33, 35, 34, 44, 45, 46, 47, 86, 48, 16, 17, 18, 19,
     21, 20,  2,  3,  4,  5,  7,  6, 13, 10,  8, 12,  9, 11, 27, 24,
     22, 26, 23, 25, 28, 38, 36, 40, 37, 39, 43, 51, 53, 49, 50, 52,
     15, 57, 41, 14,  0,  1,126,125, 42, 58, 56, 29, 54,100, 97,  0,
    187, 83,  0, 55,  0, 78,  0, 69,  0,  0,  0, 98, 96,  0, 74,188,
    189,117, 82, 79, 80, 81, 75, 76, 77, 71,190, 72, 73,124, 89,121,
     63, 64, 65, 61, 66, 67,123, 87,122,183,186,184,  0, 68,127, 88,
      0,185,110,102,104,111, 62,107, 60,109, 59,105,106,108,103,  0
]

final class Input {
    typealias Sender = (UInt32, Int32, Int32, Int32) -> Void
    private let sender: Sender
    private var waiting = [(UInt32, Int32, Int32, Int32)]()
    private var modifiers = Set<Int32>()
    private var held = Set<Int32>()
    private var buttons = Set<Int32>()
    private var inPicture = false
    private var caps = false // What the desktop was last told.
    private var suppressed: NSEvent.ModifierFlags
    /// The desktop offers its windows, so the shortcut for their list stays here.
    var apps = false
    /// While that list is open, everything stays here and nothing stays held there. AppKit doesn't see to that:
    /// for it, the picture's window still has the keyboard then.
    var paused = false { didSet { if paused { release() } } }
    /// After a click in that list, for the time of a double click.
    var noClicksUntil = 0.0
    private let phone: Bool

    init(suppressing flags: NSEvent.ModifierFlags = [], phone: Bool = false, _ send: @escaping Sender) {
        suppressed = flags
        self.phone = phone
        sender = send
    }

    private func send(_ kind: UInt32, _ a: Int32, _ b: Int32, _ c: Int32) {
        if waiting.isEmpty { return sender(kind, a, b, c) }
        if kind == 1, waiting.last?.0 == 1 { waiting.removeLast() } // Only the newest place of the mouse counts.
        waiting.append((kind, a, b, c))
    }

    /// A long text goes out in small parts, or it would fill the library's queue and the phone's. What follows waits behind it.
    private func flow() {
        let part = waiting.prefix(8)
        waiting.removeFirst(part.count)
        for (kind, a, b, c) in part { sender(kind, a, b, c) }
        if !waiting.isEmpty { DispatchQueue.main.asyncAfter(deadline: .now() + 0.03) { [weak self] in self?.flow() } }
    }

    /// A phone takes characters, so that no keyboard layout has to match. Its own keys are KEYS in android Control.kt.
    /// While an accent or a word is being composed, AppKit gets those as well.
    func writes(_ code: UInt16, _ flags: NSEvent.ModifierFlags, composing: Bool = false) -> Bool {
        guard phone, code < evdev.count, flags.isDisjoint(with: [.command, .control]) else { return false }
        return composing || ![1, 14, 15, 28, 96, 111].contains(evdev[Int(code)]) && !(102...109).contains(evdev[Int(code)])
    }

    func type(_ text: String) {
        let idle = waiting.isEmpty
        // AppKit gives arrows and function keys private characters from F700 on.
        for c in text.unicodeScalars.map(\.value) where c >= 32 && c != 127 && !(0xf700...0xf8ff).contains(c) {
            waiting.append((3, Int32(c & 0xffff), 0, Int32(2 + (c >> 16))))
        }
        if idle { flow() }
    }

    /// The phone's own Back, Home and Apps.
    func tap(_ key: Int32) { for down: Int32 in [1, 0] { send(3, key, down, 0) } }

    private func active(_ flags: NSEvent.ModifierFlags) -> NSEvent.ModifierFlags {
        suppressed.formIntersection(flags)
        return flags.subtracting(suppressed)
    }

    func release() {
        send(5, 0, 0, 0)
        modifiers.removeAll()
        held.removeAll()
        buttons.removeAll()
        inPicture = false
    }

    // Older hosts ignore this. Newer ones toggle only when the desktop disagrees.
    func syncCaps(_ flags: NSEvent.ModifierFlags = NSEvent.modifierFlags, ifChanged: Bool = false) {
        let on = flags.contains(.capsLock)
        if ifChanged && on == caps { return }
        caps = on
        send(3, 58, on ? 1 : 0, 1)
    }

    private static let sides: [(NSEvent.ModifierFlags, Int32, Int32)] = [
        (.command, 125, 126), (.shift, 42, 54), (.control, 29, 97), (.option, 56, 100)
    ]

    private func pressModifiers(_ flags: NSEvent.ModifierFlags, changed: Int32? = nil) {
        for (flag, left, right) in Self.sides {
            if !flags.contains(flag) {
                if modifiers.remove(left) != nil { up(left) }
                if modifiers.remove(right) != nil { up(right) }
            } else if let changed, changed == left || changed == right {
                if !modifiers.insert(changed).inserted {
                    modifiers.remove(changed)
                    up(changed)
                }
            } else if !modifiers.contains(left) && !modifiers.contains(right) {
                // The user can focus the window with a modifier already down.
                modifiers.insert(left)
            }
        }
        if changed != nil && flags.contains(.command) { return }
        for key in modifiers.subtracting(held) {
            held.insert(key)
            send(3, key, 1, 0)
        }
    }

    private func up(_ key: Int32) {
        if held.remove(key) != nil { send(3, key, 0, 0) }
    }

    func key(_ type: NSEvent.EventType, _ code: UInt16, _ flags: NSEvent.ModifierFlags, repeatKey: Bool) -> Bool {
        guard !paused, code < evdev.count else { return false }
        let key = evdev[Int(code)]
        guard key != 0 else { return false }
        let physical = flags.intersection([.command, .shift, .option, .control])
        let mods = active(physical)
        if type == .flagsChanged {
            if key == 58 {
                send(3, key, 1, 0)
                send(3, key, 0, 0)
                syncCaps(flags)
                return true
            }
            guard Self.sides.contains(where: { $0.1 == key || $0.2 == key }) else { return false }
            pressModifiers(mods, changed: key)
            return true
        }
        if type == .keyUp { up(key); return true }
        if (physical == .command && [16,17,15,57,41].contains(key)) ||
            (physical == [.control, .command] && key == 33) ||
            (apps && physical == [.shift, .command] && key == 24) { return false }
        if repeatKey { return true }
        if (mods == .command && [46,45,47,30,44].contains(key)) ||
            (mods == [.command, .shift] && key == 44) {
            for modifier in modifiers { up(modifier) }
            send(6, key, mods.contains(.shift) ? 1 : 0, 0)
        } else {
            pressModifiers(mods)
            held.insert(key)
            send(3, key, 1, 0)
        }
        return true
    }

    func mouse(_ type: NSEvent.EventType, button: Int, at point: CGPoint, in rect: CGRect,
               scroll: CGSize = .zero, precise: Bool = false, flags: NSEvent.ModifierFlags = []) {
        if paused { return }
        let inside = type != .mouseExited && rect.contains(point)
        let leaving = inPicture && !inside && buttons.isEmpty && (type == .mouseMoved || type == .mouseExited)
        inPicture = inside
        guard !rect.isEmpty, inside || leaving || !buttons.isEmpty else { return }
        func normalized(_ offset: CGFloat, _ size: CGFloat) -> Int32 {
            if offset <= 1 { return 0 }
            if offset >= size - 1 { return 65535 }
            return Int32((offset / size * 65535).rounded())
        }
        let x = normalized(point.x - rect.minX, rect.width)
        let y = normalized(rect.maxY - point.y, rect.height)
        switch type {
        case .mouseExited:
            if leaving { send(1, x, y, 0) }
        case .mouseMoved: send(1, x, y, 0)
        case .scrollWheel:
            pressModifiers(active(flags))
            let scale: CGFloat = precise ? 12 : 120
            func units(_ delta: CGFloat) -> Int32 {
                Int32(min(32767, max(-32768, (delta * scale).rounded())))
            }
            send(4, units(scroll.height), units(-scroll.width), x << 16 | y)
        default:
            guard (0...2).contains(button) else { return }
            let code = Int32([1, 3, 2][button])
            switch type {
            case .leftMouseDown, .rightMouseDown, .otherMouseDown:
                guard rect.contains(point), CACurrentMediaTime() >= noClicksUntil else { return }
                pressModifiers(active(flags))
                buttons.insert(code)
                send(2, x, y, code | 0x100)
            case .leftMouseUp, .rightMouseUp, .otherMouseUp:
                if buttons.remove(code) != nil { send(2, x, y, code) }
            default:
                if buttons.contains(code) { send(1, x, y, 0) }
            }
        }
    }
}

// The Rust session serializes input and drives release on lease expiry and every exit.
final class HostInput {
    private let source = CGEventSource(stateID: .privateState)
    private let post: (CGEvent) -> Void
    private let rect: CGRect
    private var part = CGRect.infinite
    private let interval = NSEvent.doubleClickInterval
    private var point: CGPoint
    private var keys = Set<UInt16>(), buttons = Set<UInt16>()
    private var previous: (button: UInt16, at: CGPoint, time: Double, count: Int64)?
    private var caps = CGEventSource.flagsState(.combinedSessionState).contains(.maskAlphaShift)
    private let queue = DispatchQueue(label: "org.lumen.input", qos: .userInteractive)
    private var edge: CGPoint?, moved: CGPoint?, pushes: DispatchWorkItem?
    /// When a key that can scroll was last down. Never over while one is held, as macOS repeats it.
    let paged = Atomic(0.0)
    /// The last key or click.
    let typed = Atomic(0.0)
    private static let paging: Set<UInt16> = [57, 102, 103, 104, 105, 106, 107, 108, 109] // Space, Home to Page Down
    var dock = { CFPreferencesCopyAppValue("orientation" as CFString, "com.apple.dock" as CFString) as? String }

    init(_ bounds: CGRect, post: @escaping (CGEvent) -> Void = { $0.post(tap: .cghidEventTap) }) {
        rect = bounds
        point = bounds.origin
        self.post = post
        source?.localEventsSuppressionInterval = 0
    }

    private static let modifiers: [UInt16: CGEventFlags] = [
        29: .maskControl, 97: .maskControl, 42: .maskShift, 54: .maskShift,
        56: .maskAlternate, 100: .maskAlternate, 125: .maskCommand, 126: .maskCommand
    ]
    private func send(_ event: CGEvent?, extra: CGEventFlags = []) {
        guard let event else { return }
        var flags = extra.union(event.flags.intersection([.maskNumericPad, .maskSecondaryFn]))
        if caps { flags.insert(.maskAlphaShift) }
        if extra.isEmpty {
            for key in keys { if let flag = Self.modifiers[key] { flags.insert(flag) } }
        }
        event.flags = flags
        post(event)
    }

    private func key(_ code: UInt16, down: Bool, extra: CGEventFlags = []) {
        guard code != 0, let index = evdev.firstIndex(of: Int32(code)) else { return }
        let event = CGEvent(keyboardEventSource: source, virtualKey: CGKeyCode(index), keyDown: down)
        if Self.modifiers[code] != nil || code == 58 { event?.type = .flagsChanged }
        send(event, extra: extra)
    }

    private func mouse(_ button: UInt16, down: Bool? = nil, from old: CGPoint? = nil) {
        let which: CGMouseButton = button == 3 ? .right : button == 2 ? .center : .left
        let type: CGEventType = switch down {
        case true?: which == .right ? .rightMouseDown : which == .center ? .otherMouseDown : .leftMouseDown
        case false?: which == .right ? .rightMouseUp : which == .center ? .otherMouseUp : .leftMouseUp
        case nil: button == 0 ? .mouseMoved : which == .right ? .rightMouseDragged : which == .center ? .otherMouseDragged : .leftMouseDragged
        }
        if down == true {
            let now = ProcessInfo.processInfo.systemUptime
            var clicks: Int64 = 1
            if let p = previous, p.button == button, now - p.time < interval,
               hypot(point.x - p.at.x, point.y - p.at.y) < 4 { clicks = p.count + 1 }
            previous = (button, point, now, clicks)
        }
        let event = CGEvent(mouseEventSource: source, mouseType: type, mouseCursorPosition: point, mouseButton: which)
        if let old {
            // Absolute coordinates stop at the display boundary, so a move in place there is a push against it.
            func delta(_ distance: CGFloat, _ position: CGFloat, _ min: CGFloat, _ max: CGFloat) -> Int64 {
                if distance == 0 && position == min { return -1 }
                if distance == 0 && position == max - 1 { return 1 }
                return Int64(distance.rounded())
            }
            event?.setIntegerValueField(.mouseEventDeltaX, value: delta(point.x - old.x, point.x, rect.minX, rect.maxX))
            event?.setIntegerValueField(.mouseEventDeltaY, value: delta(point.y - old.y, point.y, rect.minY, rect.maxY))
        }
        if down != nil { event?.setIntegerValueField(.mouseEventClickState, value: previous?.count ?? 1) }
        send(event)
    }

    /// Behind a full-screen app, the Dock comes only if the pointer keeps pushing, and no viewer can send that.
    private func push(_ left: Int = 5, after wait: Double = 0.2) {
        let next = DispatchWorkItem { [weak self] in
            guard let self else { return }
            if left > 0 {
                mouse(0, from: point)
                return push(left - 1, after: 0.06)
            }
            if let moved, let edge { point = moved; mouse(0, from: edge) }
            leave()
        }
        pushes = next
        queue.asyncAfter(deadline: .now() + wait, execute: next)
    }

    /// The Dock comes after 0.18 s without the smallest move at its edge, and a hand hardly ever holds a mouse that still.
    /// So the pointer stays where it reached the edge until it has been pushed, or has really moved.
    private func stays() -> Bool {
        let left = point.x == rect.minX, right = point.x == rect.maxX - 1
        let top = point.y == rect.minY, bottom = point.y == rect.maxY - 1
        let corner = (left || right) && (top || bottom) // It can have an action of its own.
        if let edge, !corner, hypot(point.x - edge.x, point.y - edge.y) <= 4 {
            (moved, point) = (point, edge)
            return true
        }
        leave()
        guard !corner, left || right || bottom else { return false }
        let side = dock()
        if side == "left" ? left : side == "right" ? right : bottom {
            edge = point
            push()
        }
        return false
    }

    private func leave() {
        pushes?.cancel()
        (edge, moved) = (nil, nil)
    }

    /// A viewer that sees a part of the screen can't click beside it. Its pixels are finer than the points, so an edge could.
    func sees(_ part: CGRect?) { queue.sync { self.part = part?.offsetBy(dx: rect.minX, dy: rect.minY) ?? .infinite } }

    func apply(_ kind: UInt32, _ a: UInt16, _ b: UInt16, _ c: UInt16) -> Int32 {
        queue.sync { act(kind, a, b, c) }
    }

    private func act(_ kind: UInt32, _ a: UInt16, _ b: UInt16, _ c: UInt16) -> Int32 {
        let old = point, held = !keys.isDisjoint(with: Self.paging)
        if [2, 3, 6].contains(kind) { typed.store(CACurrentMediaTime(), ordering: .relaxed) }
        if kind == 1 || kind == 2 {
            point = CGPoint(x: rect.minX + CGFloat(a) * (rect.width - 1) / 65535,
                            y: rect.minY + CGFloat(b) * (rect.height - 1) / 65535)
            point = CGPoint(x: min(max(point.x, part.minX), part.maxX - 0.01), y: min(max(point.y, part.minY), part.maxY - 0.01))
        }
        switch kind {
        case 1:
            if buttons.isEmpty && stays() { break }
            mouse(buttons.min() ?? 0, from: old)
        case 2:
            let button = c & 255, down = c & 256 != 0
            guard (1...3).contains(button), buttons.contains(button) != down else { break }
            leave()
            if down { buttons.insert(button) } else { buttons.remove(button) }
            mouse(button, down: down)
        case 3 where c > 1:
            // A character, sent as text. A held modifier would make a shortcut of it, so let go for that moment.
            guard let character = Unicode.Scalar(UInt32(c - 2) << 16 | UInt32(a)),
                  character.properties.generalCategory != .control else { break }
            let held = keys.filter { Self.modifiers[$0] != nil }
            for code in held { keys.remove(code); key(code, down: false) }
            let text = Array(String(character).utf16)
            for down in [true, false] {
                let event = CGEvent(keyboardEventSource: source, virtualKey: 0, keyDown: down)
                event?.keyboardSetUnicodeString(stringLength: text.count, unicodeString: text)
                send(event)
            }
            for code in held { keys.insert(code); key(code, down: true) }
        case 3:
            let down = b != 0
            if a == 58 && c == 1 {
                if caps != down { caps = down; key(a, down: down) }
            } else if keys.contains(a) != down, a != 0, evdev.contains(Int32(a)) {
                if down { keys.insert(a) } else { keys.remove(a) }
                if a == 58 && down { caps.toggle() }
                key(a, down: down)
            }
        case 4:
            func delta(_ v: UInt16) -> Int32 { Int32((Double(Int16(bitPattern: v)) / 12).rounded()) }
            let event = CGEvent(scrollWheelEvent2Source: source, units: .pixel, wheelCount: 2,
                                wheel1: delta(a), wheel2: -delta(b), wheel3: 0)
            event?.location = point
            send(event)
        case 5:
            leave()
            for button in buttons { mouse(button, down: false) }
            buttons.removeAll()
            for code in keys { keys.remove(code); key(code, down: false) }
            previous = nil
        case 6 where [46, 45, 47, 30, 44].contains(a):
            let extra: CGEventFlags = b == 1 ? [.maskCommand, .maskShift] : .maskCommand
            key(a, down: true, extra: extra)
            key(a, down: false, extra: extra)
        default: break
        }
        let holds = !keys.isDisjoint(with: Self.paging)
        if held || holds { paged.store(holds ? .infinity : CACurrentMediaTime(), ordering: .relaxed) }
        return !buttons.isEmpty ? 3 : keys.isEmpty ? 0 : 1
    }
}
