import AppKit

enum DeviceIcon: UInt8 { case generic = 0, desktop = 1, laptop = 2, phone = 3 }

/// The state of a computer shows in its little screen: its landscape, half of it while connecting, a person while somebody
/// uses it, nothing if it can't be opened, a plus if it's not paired yet.
enum Look { case lit, unknown, off, used, waiting, lost, found }

extension NSColor {
    /// Lumen's own colours, all in this one place: light, dark. Here is this device, there the one it controls.
    static let here = pair(0x1b5fda, 0x3b82ff), there = pair(0x0c9a8a, 0x1cc8b4), notice = pair(0xbf7810, 0xf5b84b)
    static let stop = pair(0xc22f3d, 0xff8088), quiet = pair(0x6e6e76, 0x98989f)
    static let inUse = pair(0x724300, 0xffd173) // As text.

    private static func pair(_ light: UInt32, _ dark: UInt32) -> NSColor {
        NSColor(name: nil) { rgb($0.bestMatch(from: [.aqua, .darkAqua]) == .darkAqua ? dark : light) }
    }
    fileprivate static func rgb(_ value: UInt32) -> NSColor {
        func part(_ shift: UInt32) -> CGFloat { CGFloat(value >> shift & 255) / 255 }
        return NSColor(srgbRed: part(16), green: part(8), blue: part(0), alpha: 1)
    }
}

private func outline(_ text: String) -> NSBezierPath {
    let path = NSBezierPath()
    var rest = text[...]
    while let command = rest.popFirst() {
        let end = rest.firstIndex(where: \.isLetter) ?? rest.endIndex
        let v = rest[..<end].split(separator: " ").map { CGFloat(Int($0)!) }
        rest = rest[end...]
        let points = stride(from: 0, to: v.count, by: 2).map { NSPoint(x: v[$0], y: v[$0 + 1]) }
        switch command {
        case "M": path.move(to: points[0])
        case "L": path.line(to: points[0])
        case "C": path.curve(to: points[2], controlPoint1: points[0], controlPoint2: points[1])
        default: path.close()
        }
    }
    return path
}

private func fit(_ face: Int32, in area: NSRect) -> (scale: CGFloat, x: CGFloat, y: CGFloat) {
    let scale = max(area.width / 320, area.height / 200), half = area.width / scale / 2
    return (scale, area.midX - min(max(CGFloat(lumen_face_sun(face)), half), 320 - half) * scale, area.midY - max(85, area.height / scale / 2) * scale)
}

/// Where the sun stands in that area, its colour, and how large one part of the 320 by 200 is.
func faceSun(_ face: Int32, in area: NSRect) -> (place: NSRect, color: NSColor, scale: CGFloat) {
    let (scale, x, y) = fit(face, in: area), layer = lumen_face_layer(face, 0), round = outline(String(cString: layer.path)).bounds
    return (NSRect(x: x + round.minX * scale, y: y + round.minY * scale, width: round.width * scale, height: round.height * scale),
            .rgb(lumen_face_colour(face, layer.colour)), scale)
}

/// The sun can move between the sky and the rest.
enum FacePart { case all, sky, front }

/// Fills the area in a flipped view, cutting off what is too much but not the sun.
func drawFace(_ face: Int32, in area: NSRect, _ part: FacePart = .all) {
    let (scale, x, y) = fit(face, in: area), middle = NSAffineTransform()
    middle.translateX(by: x, yBy: y)
    middle.scale(by: scale)
    middle.concat()
    let color = { NSColor.rgb(lumen_face_colour(face, $0)) }
    if part != .front {
        NSGradient(starting: color(0), ending: color(1))!.draw(from: .zero, to: NSPoint(x: 0, y: 144),
                                                             options: [.drawsBeforeStartingLocation, .drawsAfterEndingLocation])
    }
    if part == .sky { return }
    for i in Int32(part == .front ? 1 : 0)... {
        let layer = lumen_face_layer(face, i)
        guard let path = layer.path else { return }
        color(layer.colour).withAlphaComponent(CGFloat(layer.alpha) / 100).setFill()
        outline(String(cString: path)).fill()
    }
}

/// A device, 48 by 36. The frame says whose it is: this one's (here) or another one's.
func mark(_ device: DeviceIcon = .desktop, _ look: Look = .lit, here: Bool = false, face: Int32 = -1) -> NSImage {
    NSImage(size: CGSize(width: 48, height: 36), flipped: true) { _ in
        let glass = switch device {
        case .generic: NSRect(x: 7, y: 4, width: 34, height: 28)
        case .desktop: NSRect(x: 4, y: 3, width: 40, height: 24.5)
        case .laptop: NSRect(x: 8.5, y: 4, width: 31, height: 22)
        case .phone: NSRect(x: 15, y: 2, width: 18, height: 32)
        }
        let frame: NSColor = switch look {
        case .off, .unknown: .quiet
        case .used: .notice
        case .lost: .stop
        case .lit, .waiting, .found: here ? .here : .there
        }
        let shape = NSBezierPath(roundedRect: glass, xRadius: 4.5, yRadius: 4.5)
        if look != .off && look != .lost {
            NSGraphicsContext.saveGraphicsState()
            shape.addClip()
            if look == .waiting { NSBezierPath(rect: glass.divided(atDistance: glass.height / 2, from: .maxYEdge).slice).addClip() }
            NSGraphicsContext.saveGraphicsState()
            let context = NSGraphicsContext.current!.cgContext
            if look == .unknown { // The whole landscape is pale, not each layer by itself.
                context.setAlpha(0.4)
                context.beginTransparencyLayer(auxiliaryInfo: nil)
            }
            if face >= 0 { drawFace(face, in: glass) }
            else if look != .found { // This device, or one that is just being paired.
                frame.withAlphaComponent(look == .used ? 1 : 0.16).setFill()
                glass.fill(using: .sourceOver)
            }
            if look == .unknown { context.endTransparencyLayer() }
            NSGraphicsContext.restoreGraphicsState()
            if look == .used {
                if face >= 0 {
                    NSColor.rgb(0x0b1222).withAlphaComponent(0.62).setFill()
                    glass.fill(using: .sourceOver)
                }
                let top: CGFloat = device == .phone ? 4 : 0
                NSColor.white.setFill()
                NSBezierPath(ovalIn: NSRect(x: 19.8, y: 7.8 + top, width: 8.4, height: 8.4)).fill()
                let body = NSBezierPath()
                body.appendArc(withCenter: NSPoint(x: 24, y: 24 + top), radius: 8, startAngle: 180, endAngle: 360)
                body.fill()
            }
            NSGraphicsContext.restoreGraphicsState()
        }
        frame.setStroke()
        (shape.lineWidth, shape.lineCapStyle) = (2.2, .round)
        if look == .lost { shape.setLineDash([7, 5], count: 2, phase: 0) }
        shape.stroke()
        let foot = NSBezierPath()
        if look == .found {
            foot.move(to: NSPoint(x: 24, y: glass.midY - 4.5)); foot.line(to: NSPoint(x: 24, y: glass.midY + 4.5))
            foot.move(to: NSPoint(x: 19.5, y: glass.midY)); foot.line(to: NSPoint(x: 28.5, y: glass.midY))
        }
        (foot.lineWidth, foot.lineCapStyle) = (2.6, .round)
        if device == .laptop { foot.move(to: NSPoint(x: 3.5, y: 31)); foot.line(to: NSPoint(x: 44.5, y: 31)) }
        if device == .desktop { foot.move(to: NSPoint(x: 17, y: 33)); foot.line(to: NSPoint(x: 31, y: 33)) }
        foot.stroke()
        return true
    }
}
