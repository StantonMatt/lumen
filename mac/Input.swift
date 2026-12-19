import AppKit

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
    private let send: Sender
    private var modifiers = Set<Int32>()
    private var held = Set<Int32>()
    private var buttons = Set<Int32>()
    private var suppressed: NSEvent.ModifierFlags

    init(suppressing flags: NSEvent.ModifierFlags = [], _ send: @escaping Sender) {
        suppressed = flags
        self.send = send
    }

    private func active(_ flags: NSEvent.ModifierFlags) -> NSEvent.ModifierFlags {
        suppressed.formIntersection(flags)
        return flags.subtracting(suppressed)
    }

    func release() {
        send(5, 0, 0, 0)
        modifiers.removeAll()
        held.removeAll()
        buttons.removeAll()
    }

    // Older hosts ignore this. Newer ones toggle only when the desktop disagrees.
    func syncCaps(_ flags: NSEvent.ModifierFlags = NSEvent.modifierFlags) {
        send(3, 58, flags.contains(.capsLock) ? 1 : 0, 1)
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
        guard code < evdev.count else { return false }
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
            (physical == [.control, .command] && key == 33) { return false }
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
        guard !rect.isEmpty, rect.contains(point) || !buttons.isEmpty else { return }
        let x = Int32((min(1, max(0, (point.x - rect.minX) / rect.width)) * 65535).rounded())
        let y = Int32((min(1, max(0, (rect.maxY - point.y) / rect.height)) * 65535).rounded())
        switch type {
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
                guard rect.contains(point) else { return }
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
