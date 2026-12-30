import AppKit

/// One desktop on Home, as the controller describes it.
struct Row {
    let id: String
    let name: String
    var look = Look.lit
    var status: String
    var tone = NSColor.labelColor
    var detail = ""
    var hint: String?
    var last: Outcome?
    var button: String
    var enabled = true
    var paired: Bool
    var primary = false
    var icon = DeviceIcon.desktop, face: Int32 = -1
}

class Flipped: NSView {
    override var isFlipped: Bool { true }
}

private func text(_ parts: [(String, NSFont, NSColor)], truncate: NSLineBreakMode = .byTruncatingTail) -> NSTextField {
    let style = NSMutableParagraphStyle()
    style.lineBreakMode = truncate
    let value = NSMutableAttributedString()
    for (string, font, color) in parts {
        value.append(NSAttributedString(string: string, attributes: [.font: font, .foregroundColor: color, .paragraphStyle: style]))
    }
    let field = NSTextField(labelWithAttributedString: value)
    field.toolTip = value.string
    return field
}

final class RowView: Flipped {
    let id: String
    weak var app: App?
    var selected = false { didSet { needsDisplay = true } }
    var card = false // Its blue button says it.

    init(_ id: String, app: App) {
        self.id = id
        self.app = app
        super.init(frame: .zero)
    }

    required init?(coder: NSCoder) { fatalError() }

    override func mouseDown(with event: NSEvent) {
        app?.select(id)
        if event.clickCount == 2 { app?.activate(id) }
    }

    override func menu(for event: NSEvent) -> NSMenu? {
        app?.select(id)
        return app?.options(id)
    }

    override func draw(_ dirtyRect: NSRect) {
        guard selected, !card else { return }
        NSColor.controlAccentColor.withAlphaComponent(0.13).setFill()
        bounds.fill()
    }
}

/// The landscape of a computer across its card. It fades over when it lights up or goes dark.
private final class Scene: Flipped {
    private static var pictures = [String: NSImage]()
    /// How bright it was, or how much shade lay on it, what it's going to be, and since when.
    struct Glow {
        var from: Float = 0.4, to: Float = 0.4, since = 0.0
        /// As `move` does it, closely enough to go on from there.
        var now: Float { to + (from - to) * pow(1 - Float(min(1, max(0, (CACurrentMediaTime() - since) / 0.2))), 4) }
        /// One that is still going on goes on, also in a new list.
        func on(to next: Float) -> Glow { to == next ? self : Glow(from: now, to: next, since: CACurrentMediaTime()) }
    }
    let glow: Glow, dusk: Glow
    private let row: Row, dark: Bool

    init(_ row: Row, _ last: Glow, _ shade: Glow, dark: Bool) {
        (self.row, self.dark) = (row, dark)
        let light: Float = switch row.look {
        case .off, .lost: 0
        // Until there is an answer it stays as it was.
        case .unknown: row.status == "Checking…" ? max(last.to, 0.4) : 0.4
        default: 1
        }
        (glow, dusk) = (last.on(to: light), shade.on(to: row.look == .used ? 1 : 0))
        super.init(frame: .zero)
        wantsLayer = true
    }
    required init?(coder: NSCoder) { fatalError() }

    /// [since]: when the computer began to connect, if it does.
    func build(since: Double?) {
        effectiveAppearance.performAsCurrentDrawingAppearance { layer?.backgroundColor = NSColor.quaternaryLabelColor.cgColor }
        if row.face >= 0 { landscape(since) }
        guard row.face < 0 || [.off, .lost, .used].contains(row.look) else { return }
        let device = NSImageView(image: mark(row.icon, row.look, face: row.face))
        device.imageScaling = .scaleProportionallyUpOrDown
        device.frame = NSRect(x: bounds.midX - 44, y: bounds.midY - 33, width: 88, height: 66)
        addSubview(device)
    }

    private func landscape(_ since: Double?) {
        let land = Flipped(frame: bounds), still = NSWorkspace.shared.accessibilityDisplayShouldReduceMotion
        land.wantsLayer = true
        if let since, !still {
            land.subviews = [picture(.sky), sun(since + 0.6), picture(.front)]
        } else { land.addSubview(picture(.all)) }
        // At night, and while somebody uses it.
        for (color, there) in [(NSColor.black.withAlphaComponent(dark ? 0.16 : 0), 1 - dusk.to), (NSColor(srgbRed: 0.043, green: 0.07, blue: 0.133, alpha: 0.62), dusk.to)] {
            let shade = NSView(frame: bounds)
            shade.wantsLayer = true
            shade.layer?.backgroundColor = color.cgColor
            shade.alphaValue = CGFloat(there)
            land.addSubview(shade)
            if dusk.now != dusk.to { move(shade.layer, "opacity", from: there == dusk.to ? dusk.from : 1 - dusk.from, since: dusk.since) }
        }
        land.alphaValue = CGFloat(glow.to)
        addSubview(land)
        if glow.now != glow.to { move(land.layer, "opacity", from: glow.from, since: glow.since) }
    }

    private func picture(_ part: FacePart) -> NSView {
        let face = row.face, key = "\(face) \(bounds.size) \(part)"
        let image = Self.pictures[key] ?? NSImage(size: bounds.size, flipped: true) { drawFace(face, in: $0, part); return true }
        Self.pictures[key] = image
        let view = NSImageView(image: image)
        view.frame = bounds
        return view
    }

    /// While a computer connects its sun rises a little, glows and sinks again. A quick connection stays still.
    /// Core Animation moves it without this app.
    private func sun(_ begin: Double) -> NSView {
        let view = Flipped(frame: bounds), (place, color, scale) = faceSun(row.face, in: bounds)
        view.wantsLayer = true
        let glow = CAGradientLayer(), disc = CALayer()
        glow.type = .radial
        glow.colors = [color.withAlphaComponent(0.75).cgColor, color.withAlphaComponent(0).cgColor]
        (glow.startPoint, glow.endPoint) = (CGPoint(x: 0.5, y: 0.5), CGPoint(x: 1, y: 1))
        glow.frame = place.insetBy(dx: -0.65 * place.width, dy: -0.65 * place.height)
        glow.opacity = 0
        (disc.frame, disc.cornerRadius, disc.backgroundColor) = (place, place.width / 2, color.cgColor)
        for (layer, key, to) in [(glow, "opacity", 1), (glow, "transform.translation.y", -9 * scale), (disc, "transform.translation.y", -9 * scale)] as [(CALayer, String, CGFloat)] {
            let up = CABasicAnimation(keyPath: key)
            (up.fromValue, up.toValue, up.duration, up.autoreverses, up.repeatCount) = (0, to, 1.8, true, .infinity)
            (up.beginTime, up.timingFunction) = (begin, CAMediaTimingFunction(name: .easeInEaseOut))
            layer.add(up, forKey: key)
        }
        view.layer?.sublayers = [glow, disc]
        return view
    }
}

/// Home lists paired desktops, then hosts found on Tailscale. One row is always selected.
final class Home: Flipped {
    weak var app: App?
    let scroll = NSScrollView()
    let list = Flipped()
    private(set) var order = [String]()
    private var names = [String: String]()
    private var typed = ("", Date.distantPast)
    private var glow = [String: Scene.Glow](), dusk = [String: Scene.Glow]()
    private let toggle = NSSwitch() // One for every list, so that it slides on, and nothing is replaced under a finger.
    private var waiting: (String, Double)? // Which computer connects, and since when.

    override init(frame: NSRect) {
        super.init(frame: frame)
        scroll.drawsBackground = false
        scroll.hasVerticalScroller = true
        scroll.autohidesScrollers = true
        list.autoresizingMask = .width
        scroll.documentView = list
        addSubview(scroll)
    }

    required init?(coder: NSCoder) { fatalError() }

    override var acceptsFirstResponder: Bool { true }

    func revealSelection() {
        for box in list.subviews {
            for case let row as RowView in box.subviews where row.selected {
                let rect = row.convert(row.bounds, to: list)
                let top = row.frame.minY == 0 ? max(0, rect.minY - 36) : rect.minY
                let bottom = row.id == order.last ? list.bounds.height : rect.maxY
                list.scrollToVisible(NSRect(x: 0, y: top, width: 1, height: bottom - top))
            }
        }
    }

    // Layer colours are resolved when drawn, so draw again in the new appearance.
    override func viewDidChangeEffectiveAppearance() {
        super.viewDidChangeEffectiveAppearance()
        if window?.isVisible == true { app?.render() } // Showing it draws it anyway.
    }

    override func keyDown(with event: NSEvent) {
        let step = [125: 1, 126: -1][Int(event.keyCode)]
        if let step, let index = order.firstIndex(of: app?.selected ?? "") {
            app?.select(order[max(0, min(order.count - 1, index + step))])
            return
        }
        guard let letters = event.characters?.lowercased(), letters.allSatisfy({ $0.isLetter || $0.isNumber || $0 == "-" }),
              !letters.isEmpty, event.modifierFlags.isDisjoint(with: [.command, .control]) else {
            return super.keyDown(with: event)
        }
        typed = ((Date().timeIntervalSince(typed.1) < 1 ? typed.0 : "") + letters, Date())
        if let id = order.first(where: { names[$0]?.lowercased().hasPrefix(typed.0) == true }) { app?.select(id) }
    }

    func show(paired: [Row], found: [Row], selected: String?, offline: Bool = false, empty: NSView? = nil) {
        subviews = [scroll]
        list.subviews = []
        let next = paired.first { $0.look == .waiting }?.id
        if next != waiting?.0 { waiting = next.map { ($0, CACurrentMediaTime()) } }
        order = (paired + found).map(\.id)
        names = Dictionary((paired + found).map { ($0.id, $0.name) }, uniquingKeysWith: { a, _ in a })
        scroll.frame = bounds
        scroll.autoresizingMask = [.width, .height]
        let width = scroll.contentSize.width
        list.frame.size.width = width
        var bottom: CGFloat = 0
        let sections = [("This Mac", [app!.hosting.row]), ("Devices", paired), ("Found on Tailscale", found)]
        for (title, rows) in sections where !rows.isEmpty {
            let header = text([(title, .systemFont(ofSize: 11.5, weight: .semibold), .secondaryLabelColor)])
            header.frame = NSRect(x: 22, y: bottom + (bottom == 0 ? 6 : 14), width: 200, height: 16)
            list.addSubview(header)
            if offline && title == "Devices" { list.addSubview(notice(right: width - 22, y: header.frame.minY)) }
            let box = title == "Devices" && rows.count <= 2 ? cards(rows, selected: selected, width: width - 32) : box(rows, selected: selected, width: width - 32)
            box.frame.origin = NSPoint(x: 16, y: header.frame.maxY + 6)
            list.addSubview(box)
            bottom = box.frame.maxY
        }
        list.frame.size.height = bottom + 18
        if let empty { // In the middle of what is left.
            let room = max(empty.frame.height + 32, scroll.contentSize.height - bottom)
            empty.frame.origin = NSPoint(x: ((width - empty.frame.width) / 2).rounded(), y: (bottom + (room - empty.frame.height) / 2).rounded())
            list.frame.size.height = bottom + room
            list.addSubview(empty)
        }
    }

    /// Beside the heading, on a line that is there anyway.
    private func notice(right: CGFloat, y: CGFloat) -> NSView {
        let help = app!.withoutTailscale
        let line = NSStackView(views: [text([([help.title, help.detail].filter { !$0.isEmpty }.joined(separator: " · "), .systemFont(ofSize: 11.5, weight: .semibold), .inUse)])])
        if let title = help.button {
            let open = NSButton(title: title, target: app, action: #selector(App.openTailscale))
            (open.isBordered, open.font, open.contentTintColor, open.keyEquivalent) = (false, .systemFont(ofSize: 11.5, weight: .semibold), .linkColor, "\r")
            line.addArrangedSubview(open)
        }
        line.spacing = 10
        let size = line.fittingSize
        line.frame = NSRect(x: right - size.width, y: y + (16 - size.height) / 2, width: size.width, height: size.height)
        return line
    }

    func center(_ title: String, detail: String, spin: Bool, button: String? = nil, action: Selector? = nil) {
        let stack = NSStackView()
        stack.orientation = .vertical
        stack.spacing = 8
        let devices = link(.laptop, .desktop, other: spin ? .found : .off, waits: spin)
        for (side, length) in [(devices.widthAnchor, 180), (devices.heightAnchor, 41)] as [(NSLayoutDimension, CGFloat)] {
            side.constraint(equalToConstant: length).isActive = true
        }
        stack.addArrangedSubview(devices)
        stack.setCustomSpacing(16, after: devices)
        stack.addArrangedSubview(text([(title, .systemFont(ofSize: 17, weight: .semibold), .labelColor)]))
        if !detail.isEmpty { stack.addArrangedSubview(text([(detail, .systemFont(ofSize: 12), .secondaryLabelColor)])) }
        if let button {
            let retry = NSButton(title: button, target: app, action: action)
            retry.keyEquivalent = "\r"
            retry.controlSize = .large
            stack.setCustomSpacing(14, after: stack.arrangedSubviews.last!)
            stack.addArrangedSubview(retry)
        }
        stack.frame.size = stack.fittingSize
        show(paired: [], found: [], selected: nil, empty: stack)
    }

    private func button(_ title: String, _ action: Selector?, id: String? = nil) -> NSButton {
        let button = NSButton(title: title, target: app, action: action)
        button.controlSize = .large
        button.identifier = id.map { NSUserInterfaceItemIdentifier($0) }
        let width = max(104, button.fittingSize.width) // Wide enough for all of a row's names, so that it never moves.
        button.frame.size = NSSize(width: width, height: button.fittingSize.height)
        return button
    }

    private func frame(_ box: NSView) {
        box.wantsLayer = true
        box.layer?.cornerRadius = 11
        box.layer?.borderWidth = 1
        box.layer?.masksToBounds = true
        effectiveAppearance.performAsCurrentDrawingAppearance {
            box.layer?.backgroundColor = NSColor.controlBackgroundColor.cgColor
            box.layer?.borderColor = NSColor.separatorColor.cgColor
        }
    }

    private func cards(_ rows: [Row], selected: String?, width: CGFloat) -> NSView {
        let each = rows.count == 1 ? width : (width - 12) / 2, box = Flipped()
        for (index, row) in rows.enumerated() {
            let view = card(row, x: CGFloat(index) * (each + 12), width: each, alone: rows.count == 1)
            view.selected = row.id == selected
            box.addSubview(view)
            box.frame.size = NSSize(width: width, height: view.frame.height)
        }
        return box
    }

    private func box(_ rows: [Row], selected: String?, width: CGFloat) -> NSView {
        let box = Flipped(frame: NSRect(x: 0, y: 0, width: width, height: 0))
        box.autoresizingMask = .width
        frame(box)
        var y: CGFloat = 0
        for (index, row) in rows.enumerated() {
            let view = self.row(row, width: width)
            view.selected = row.id == selected
            view.frame.origin.y = y
            if index > 0, !view.selected, rows[index - 1].id != selected {
                let line = NSBox(frame: NSRect(x: 60, y: y, width: width - 60, height: 1))
                line.boxType = .separator
                line.autoresizingMask = .width
                box.addSubview(line)
            }
            box.addSubview(view, positioned: .below, relativeTo: nil)
            y += view.frame.height
        }
        box.frame.size = NSSize(width: width, height: y)
        return box
    }

    private func row(_ row: Row, width: CGFloat) -> RowView {
        let view = RowView(row.id, app: app!), local = row.id.isEmpty
        // Room for all three lines from the start, so that nothing below moves when one comes or goes.
        let height: CGFloat = row.paired && !local ? 71 : 58
        view.frame.size = NSSize(width: width, height: height)
        view.autoresizingMask = .width
        let action = action(row, in: view)
        let right: CGFloat = row.paired || app!.paired.count > 2 ? 44 : 14 // Below the buttons of other rows.
        action.setFrameOrigin(NSPoint(x: width - right - action.frame.width, y: (height - action.frame.height) / 2))
        let icons = NSImageView(image: mark(local ? .laptop : row.icon, row.look, here: local, face: row.face))
        icons.frame = NSRect(x: 8, y: (height - 33) / 2, width: 44, height: 33)
        icons.imageScaling = .scaleProportionallyDown
        view.addSubview(icons)
        lines(row, in: view, x: 60, y: row.paired && !local ? 9 : 11, width: action.frame.minX - 70)
        if row.paired { more(row, in: view, at: NSPoint(x: width - 38, y: (height - 28) / 2)) }
        return view
    }

    /// One or two computers get room for their landscape.
    private func card(_ row: Row, x: CGFloat, width: CGFloat, alone: Bool) -> RowView {
        let view = RowView(row.id, app: app!), top: CGFloat = alone ? 220 : 170
        view.card = true
        view.frame = NSRect(x: x, y: 0, width: width, height: top + (alone ? 76 : 98))
        frame(view)
        let scene = Scene(row, glow[row.id] ?? .init(), dusk[row.id] ?? .init(from: 0, to: 0), dark: effectiveAppearance.bestMatch(from: [.aqua, .darkAqua]) == .darkAqua)
        (glow[row.id], dusk[row.id]) = (scene.glow, scene.dusk)
        scene.frame = NSRect(x: 0, y: 0, width: width, height: top)
        scene.build(since: row.look == .waiting ? waiting?.1 : nil)
        view.addSubview(scene)
        let action = action(row, in: view)
        if alone {
            action.setFrameOrigin(NSPoint(x: width - 48 - action.frame.width, y: top + ((76 - action.frame.height) / 2).rounded()))
            lines(row, in: view, x: 16, y: top + 11, width: action.frame.minX - 28)
            more(row, in: view, at: NSPoint(x: width - 40, y: top + 24))
        } else {
            action.setFrameOrigin(NSPoint(x: width - 10 - action.frame.width, y: top + 35))
            lines(row, in: view, x: 14, y: top + 11, width: width - 28, beside: action)
            more(row, in: view, at: NSPoint(x: width - 38, y: top + 6))
        }
        return view
    }

    private func action(_ row: Row, in view: RowView) -> NSControl {
        view.setAccessibilityLabel(row.name)
        let action: NSControl
        if row.id.isEmpty {
            view.app = nil
            let hosting = app!.hosting
            func state() -> NSControl.StateValue { hosting.enabled || hosting.settingUp ? .on : .off }
            if toggle.target == nil || NSWorkspace.shared.accessibilityDisplayShouldReduceMotion { toggle.state = state() }
            else { DispatchQueue.main.async { [toggle] in if toggle.state != state() { toggle.animator().state = state() } } } // Once it has its place.
            toggle.target = hosting
            toggle.action = #selector(Hosting.toggle(_:))
            toggle.setAccessibilityLabel("Control from my devices")
            toggle.sizeToFit()
            if row.button.isEmpty { action = toggle } else { // Somebody is connected, or macOS doesn't allow it.
                let end = button(row.button, row.look == .used ? #selector(Hosting.disconnect) : #selector(Hosting.askPermissions)), both = NSControl()
                end.target = hosting
                both.frame.size = NSSize(width: end.frame.width + 12 + toggle.frame.width, height: end.frame.height)
                toggle.frame.origin = NSPoint(x: end.frame.width + 12, y: (end.frame.height - toggle.frame.height) / 2)
                both.subviews = [end, toggle]
                action = both
            }
        } else {
            let press = button(row.button, #selector(App.press(_:)), id: row.id)
            press.isEnabled = row.enabled
            if !row.paired { press.setAccessibilityLabel("\(row.button) \(row.name), not paired") }
            press.keyEquivalent = row.button == "Cancel" ? "\u{1b}" : row.primary ? "\r" : ""
            action = press
        }
        action.autoresizingMask = .minXMargin
        view.addSubview(action)
        return action
    }

    /// Name, state, and what to do now or how it ended. [beside]: the state shares its line with this button.
    private func lines(_ row: Row, in view: RowView, x: CGFloat, y: CGFloat, width: CGFloat, beside: NSView? = nil) {
        let name = text([(row.name, .systemFont(ofSize: beside == nil ? 13.5 : 14, weight: .semibold), .labelColor)], truncate: .byTruncatingMiddle)
        let state = text([(row.status, .systemFont(ofSize: 12), row.tone),
                          (row.detail.isEmpty ? "" : " · " + row.detail, .systemFont(ofSize: 12), row.tone == .inUse ? .inUse : .secondaryLabelColor)],
                         truncate: beside == nil ? .byTruncatingTail : .byWordWrapping)
        name.frame = NSRect(x: x, y: y, width: width - (beside == nil ? 0 : 28), height: 18)
        state.frame = NSRect(x: x, y: beside.map { $0.frame.midY - 8 } ?? y + 19.5, width: beside.map { $0.frame.minX - x - 6 } ?? width, height: 16)
        if beside != nil { // The longest reasons take two lines.
            state.maximumNumberOfLines = 2
            state.cell?.wraps = true
            let need = state.cell!.cellSize(forBounds: NSRect(x: 0, y: 0, width: state.frame.width, height: 100)).height
            state.frame = state.frame.insetBy(dx: 0, dy: (16 - max(16, need)) / 2)
        }
        let below = beside.map { $0.frame.maxY + 5 } ?? y + 37
        var last = [NSView]()
        if let hint = row.hint { // One of the two. What to do now matters more.
            last = [text([(hint, .systemFont(ofSize: 12), .secondaryLabelColor)])]
            last[0].frame = NSRect(x: x, y: below, width: width, height: 16)
        } else if let end = row.last {
            let color: NSColor = switch end.kind {
            case .you: .secondaryLabelColor
            case .failed, .ended: .systemRed
            case .stopped: .systemOrange
            case .inUse: .inUse
            }
            // Only what went wrong, and only today.
            let loud = Calendar.current.isDateInToday(end.at) && end.kind != .you && end.reason != ending(17)
            // What doesn't fit whole is left out, from the end. The tooltip has it all.
            var parts = end.detail().components(separatedBy: " · ")
            func line() -> NSTextField {
                text([(end.title, .systemFont(ofSize: 12, weight: loud && end.kind != .inUse ? .semibold : .regular), loud ? color : .secondaryLabelColor),
                      (parts.joined(separator: " · "), .systemFont(ofSize: 12), .secondaryLabelColor)])
            }
            var history = line()
            let all = history.toolTip
            while history.intrinsicContentSize.width > width, parts.count > 1 {
                parts.removeLast()
                history = line()
            }
            history.toolTip = all
            history.frame = NSRect(x: x, y: below, width: width, height: 16)
            last = [history]
        }
        for line in [name, state] + last {
            line.autoresizingMask = .width
            view.addSubview(line)
        }
    }

    private func more(_ row: Row, in view: RowView, at place: NSPoint) {
        let more = NSButton(image: NSImage(systemSymbolName: "ellipsis", accessibilityDescription: nil)!,
                            target: app, action: #selector(App.more(_:)))
        let local = row.id.isEmpty
        if local { more.target = app!.hosting; more.action = #selector(Hosting.more(_:)) }
        more.identifier = NSUserInterfaceItemIdentifier(row.id)
        more.title = ""
        more.setAccessibilityLabel(local ? "This Mac options" : "Device options")
        more.autoresizingMask = .minXMargin
        more.isBordered = false
        more.contentTintColor = .secondaryLabelColor
        more.frame = NSRect(origin: place, size: NSSize(width: 28, height: 28))
        view.addSubview(more)
    }
}
