import AppKit

extension NSColor {
    /// Lumen's own colours, all in this one place: light, dark. Here is this device, there the one it controls.
    static let here = pair(0x1b5fda, 0x3b82ff), there = pair(0x0c9a8a, 0x1cc8b4), notice = pair(0xbf7810, 0xf5b84b)
    static let stop = pair(0xc22f3d, 0xff8088), quiet = pair(0x6e6e76, 0x98989f)
    static let inUse = pair(0x724300, 0xffd173) // As text.

    private static func pair(_ light: UInt32, _ dark: UInt32) -> NSColor {
        NSColor(name: nil) { rgb($0.bestMatch(from: [.aqua, .darkAqua]) == .darkAqua ? dark : light) }
    }
    static func rgb(_ value: UInt32) -> NSColor {
        func part(_ shift: UInt32) -> CGFloat { CGFloat(value >> shift & 255) / 255 }
        return NSColor(srgbRed: part(16), green: part(8), blue: part(0), alpha: 1)
    }
}
