import AppKit

extension NSColor {
    static let inUse = NSColor(name: nil) { appearance in
        appearance.bestMatch(from: [.aqua, .darkAqua]) == .darkAqua
            ? NSColor(srgbRed: 1, green: 209/255, blue: 115/255, alpha: 1)
            : NSColor(srgbRed: 114/255, green: 67/255, blue: 0, alpha: 1)
    }
}

/// One desktop on Home, as the controller describes it.
struct Row {
    enum Mark { case dot, ring, clock, dash, spin }
    let id: String
    let name: String
    var mark = Mark.dot
    var tint = NSColor.systemGreen
    var status: String
    var tone = NSColor.labelColor
    var detail = ""
    var hint: String?
    var last: Outcome?
    var button: String
    var enabled = true
    var paired: Bool
    var primary = false
    var phone = false
}

struct Banner {
    let symbol: String, tint: NSColor, title: String, detail: String?, button: String, action: Selector
    var dismiss: Selector?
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

private func symbol(_ name: String, _ tint: NSColor, size: CGFloat) -> NSImageView {
    let view = NSImageView(image: NSImage(systemSymbolName: name, accessibilityDescription: nil)!
        .withSymbolConfiguration(.init(pointSize: size, weight: .semibold))!)
    view.contentTintColor = tint
    return view
}

final class RowView: Flipped {
    let id: String
    weak var app: App?
    var selected = false { didSet { needsDisplay = true } }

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
        guard selected else { return }
        NSColor.controlAccentColor.withAlphaComponent(0.13).setFill()
        bounds.fill()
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
        app?.render()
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

    /// Returns the content height, so the window can fit up to its limit.
    func show(banner: Banner?, paired: [Row], found: [Row], selected: String?, width: CGFloat, empty: NSView? = nil) -> CGFloat {
        subviews = [scroll]
        list.subviews = []
        order = (paired + found).map(\.id)
        names = Dictionary((paired + found).map { ($0.id, $0.name) }, uniquingKeysWith: { a, _ in a })
        var y: CGFloat = 2
        if let banner {
            let view = self.banner(banner, width: width - 32)
            view.frame.origin = NSPoint(x: 16, y: 8)
            addSubview(view)
            y = view.frame.maxY + 6
        }
        scroll.frame = NSRect(x: 0, y: y, width: width, height: max(0, bounds.height - y))
        scroll.autoresizingMask = [.width, .height]
        list.frame.size.width = scroll.contentSize.width
        var bottom: CGFloat = 0
        let sections = [("This Mac", [app!.hosting.row]), ("Paired", paired), ("Found on Tailscale", found)]
        for (title, rows) in sections where !rows.isEmpty {
            let header = text([(title, .systemFont(ofSize: 11.5, weight: .semibold), .secondaryLabelColor)])
            header.frame = NSRect(x: 22, y: bottom + (bottom == 0 ? 4 : 14), width: 300, height: 16)
            list.addSubview(header)
            let box = box(rows, selected: selected, width: list.frame.width - 32)
            box.frame.origin = NSPoint(x: 16, y: header.frame.maxY + 6)
            list.addSubview(box)
            bottom = box.frame.maxY
        }
        list.frame.size.height = bottom + (empty == nil ? 18 : 146)
        if let empty {
            empty.frame.origin.y += bottom
            list.addSubview(empty)
        }
        return y + list.frame.height
    }

    func center(_ title: String, detail: String, spin: Bool, button: String? = nil, action: Selector? = nil) {
        let stack = NSStackView()
        stack.orientation = .vertical
        stack.spacing = 8
        if spin {
            let spinner = NSProgressIndicator()
            spinner.style = .spinning
            spinner.startAnimation(nil)
            stack.addArrangedSubview(spinner)
        }
        stack.addArrangedSubview(text([(title, .systemFont(ofSize: 17, weight: .semibold), .labelColor)]))
        if !detail.isEmpty { stack.addArrangedSubview(text([(detail, .systemFont(ofSize: 12), .secondaryLabelColor)])) }
        if let button {
            let retry = NSButton(title: button, target: app, action: action)
            retry.keyEquivalent = "\r"
            retry.controlSize = .large
            stack.setCustomSpacing(14, after: stack.arrangedSubviews.last!)
            stack.addArrangedSubview(retry)
        }
        let size = stack.fittingSize
        stack.frame = NSRect(x: (bounds.width - size.width) / 2, y: (146 - size.height) / 2,
                             width: size.width, height: size.height)
        stack.autoresizingMask = [.minXMargin, .maxXMargin, .minYMargin, .maxYMargin]
        _ = show(banner: nil, paired: [], found: [], selected: nil, width: bounds.width, empty: stack)
    }

    private func button(_ title: String, _ action: Selector?, id: String? = nil) -> NSButton {
        let button = NSButton(title: title, target: app, action: action)
        button.controlSize = .large
        button.identifier = id.map { NSUserInterfaceItemIdentifier($0) }
        let width = max(84, button.fittingSize.width)
        button.frame.size = NSSize(width: width, height: button.fittingSize.height)
        return button
    }

    private func banner(_ banner: Banner, width: CGFloat) -> NSView {
        let view = Flipped(frame: NSRect(x: 0, y: 0, width: width, height: banner.detail == nil ? 48 : 56))
        view.wantsLayer = true
        view.layer?.cornerRadius = 11
        view.layer?.borderWidth = 1
        view.layer?.backgroundColor = banner.tint.withAlphaComponent(0.1).cgColor
        view.layer?.borderColor = banner.tint.withAlphaComponent(0.35).cgColor
        let icon = symbol(banner.symbol, banner.tint, size: 17)
        icon.frame = NSRect(x: 14, y: view.frame.height / 2 - 12, width: 24, height: 24)
        var parts = [(banner.title, NSFont.systemFont(ofSize: 13.5, weight: .semibold), NSColor.labelColor)]
        if let detail = banner.detail { parts.append(("\n" + detail, .systemFont(ofSize: 12), .secondaryLabelColor)) }
        let label = text(parts)
        label.maximumNumberOfLines = 2
        let action = button(banner.button, banner.action)
        action.keyEquivalent = "\r"
        let right = width - (banner.dismiss == nil ? 14 : 44)
        action.frame.origin = NSPoint(x: right - action.frame.width, y: (view.frame.height - action.frame.height) / 2)
        let height = label.fittingSize.height
        label.frame = NSRect(x: 48, y: (view.frame.height - height) / 2, width: action.frame.minX - 56, height: height)
        view.subviews = [icon, label, action]
        if let dismiss = banner.dismiss {
            let close = NSButton(image: NSImage(systemSymbolName: "xmark", accessibilityDescription: "Dismiss")!,
                                 target: app, action: dismiss)
            close.isBordered = false
            close.contentTintColor = .secondaryLabelColor
            close.frame = NSRect(x: width - 38, y: view.frame.height / 2 - 12, width: 24, height: 24)
            view.addSubview(close)
        }
        return view
    }

    private func box(_ rows: [Row], selected: String?, width: CGFloat) -> NSView {
        let box = Flipped(frame: NSRect(x: 0, y: 0, width: width, height: 0))
        box.autoresizingMask = .width
        box.wantsLayer = true
        box.layer?.cornerRadius = 11
        box.layer?.borderWidth = 1
        box.layer?.masksToBounds = true
        box.layer?.backgroundColor = NSColor.controlBackgroundColor.cgColor
        box.layer?.borderColor = NSColor.separatorColor.cgColor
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
        let view = RowView(row.id, app: app!)
        view.setAccessibilityLabel(row.name)
        let local = row.id.isEmpty
        let action: NSControl
        if local {
            view.app = nil
            let toggle = NSSwitch()
            toggle.target = app!.hosting
            toggle.action = #selector(Hosting.toggle(_:))
            toggle.state = app!.hosting.enabled || app!.hosting.settingUp ? .on : .off
            toggle.setAccessibilityLabel(row.name)
            toggle.sizeToFit()
            action = toggle
        } else {
            let press = button(row.button, #selector(App.press(_:)), id: row.id)
            press.isEnabled = row.enabled
            press.keyEquivalent = row.button == "Cancel" ? "\u{1b}" : row.primary ? "\r" : ""
            action = press
        }
        action.autoresizingMask = .minXMargin
        action.frame.origin.x = width - 44 - action.frame.width
        var lines: [NSView] = [text([(row.name, .systemFont(ofSize: 13.5, weight: .semibold), .labelColor)], truncate: .byTruncatingMiddle)]
        let glyph: NSView = switch row.mark {
        case .spin: {
            let spinner = NSProgressIndicator()
            spinner.style = .spinning
            spinner.controlSize = .mini
            spinner.startAnimation(nil)
            return spinner
        }()
        case .dot, .ring: symbol(row.mark == .dot ? "circle.fill" : "circle", row.tint, size: 7)
        case .clock: symbol("clock.fill", row.tint, size: 12)
        case .dash: symbol("minus", row.tint, size: 9)
        }
        lines.append(text([(row.status, .systemFont(ofSize: 12), row.tone),
                           (row.detail.isEmpty ? "" : " · " + row.detail, .systemFont(ofSize: 12), row.tone == .inUse ? .inUse : .secondaryLabelColor)]))
        if let hint = row.hint { lines.append(text([(hint, .systemFont(ofSize: 12), .secondaryLabelColor)])) }
        var icon: NSView?
        if let last = row.last {
            let (name, tint): (String, NSColor) = switch last.kind {
            case .you: ("checkmark.circle", .secondaryLabelColor)
            case .failed: ("exclamationmark.triangle.fill", .systemRed)
            case .stopped: ("exclamationmark.triangle.fill", .systemOrange)
            case .ended: ("xmark.circle.fill", .systemRed)
            case .inUse: ("circle.fill", .inUse)
            }
            icon = symbol(name, tint, size: 10)
            lines.append(text([(last.title, .systemFont(ofSize: 12, weight: last.kind == .inUse ? .regular : .semibold), tint),
                               (last.detail(), .systemFont(ofSize: 12), .secondaryLabelColor)]))
        }
        let heights = lines.map { $0 === lines[0] ? 18.0 : 16.0 }
        let height = max(58, heights.reduce(18, +) + CGFloat(lines.count - 1) * 1.5)
        view.frame.size = NSSize(width: width, height: height)
        view.autoresizingMask = .width
        let icons = NSImageView(image: mark(local ? .laptop : row.phone ? .phone : .desktop))
        icons.frame = NSRect(x: 12, y: (height - 27) / 2, width: 36, height: 27)
        var y = (height - heights.reduce(0, +) - CGFloat(lines.count - 1) * 1.5) / 2
        let textWidth = action.frame.minX - 70
        for (index, (line, h)) in zip(lines, heights).enumerated() {
            let indent: CGFloat = index == 0 || index == 2 && row.hint != nil ? 0 : 16
            line.frame = NSRect(x: 60 + indent, y: y, width: textWidth - indent, height: h)
            line.autoresizingMask = .width
            y += h + 1.5
        }
        glyph.frame = NSRect(x: 60, y: lines[1].frame.minY + 2, width: 11, height: 12)
        icon?.frame = NSRect(x: 59, y: lines.last!.frame.minY + 1.5, width: 13, height: 13)
        action.frame.origin.y = (height - action.frame.height) / 2
        view.subviews = [icons, glyph] + lines + [action] + (icon.map { [$0] } ?? [])
        if row.paired {
            let more = NSButton(image: NSImage(systemSymbolName: "ellipsis", accessibilityDescription: nil)!,
                                target: app, action: #selector(App.more(_:)))
            if local { more.target = app!.hosting; more.action = #selector(Hosting.more(_:)) }
            more.identifier = NSUserInterfaceItemIdentifier(row.id)
            more.title = ""
            more.setAccessibilityLabel(local ? "This Mac options" : "Device options")
            more.autoresizingMask = .minXMargin
            more.isBordered = false
            more.contentTintColor = .secondaryLabelColor
            more.frame = NSRect(x: width - 38, y: (height - 28) / 2, width: 28, height: 28)
            view.addSubview(more)
        }
        return view
    }
}
