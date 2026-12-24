import AppKit

enum DeviceIcon: UInt8 { case generic = 0, desktop = 1, laptop = 2, phone = 3 }

func mark(_ device: DeviceIcon = .desktop) -> NSImage {
    NSImage(size: CGSize(width: 48, height: 36), flipped: true) { _ in
        let rect: CGRect
        switch device {
        case .generic: rect = CGRect(x: 8, y: 2, width: 32, height: 32)
        case .desktop: rect = CGRect(x: 1, y: 1, width: 46, height: 28)
        case .laptop: rect = CGRect(x: 6, y: 2, width: 36, height: 25)
        case .phone: rect = CGRect(x: 15, y: 1, width: 18, height: 34)
        }
        let path = NSBezierPath(roundedRect: rect, xRadius: 4, yRadius: 4)
        NSGradient(colors: [NSColor(srgbRed: 0.10, green: 0.35, blue: 0.78, alpha: 1),
                            NSColor(srgbRed: 0.09, green: 0.52, blue: 0.84, alpha: 1),
                            NSColor(srgbRed: 0.38, green: 0.84, blue: 0.81, alpha: 1)])?.draw(in: path, angle: 45)
        func shape(_ points: [(Int, Int)], _ color: NSColor, stroke: Bool = false) {
            let line = NSBezierPath()
            for (x,y) in points {
                let point = NSPoint(x: x, y: y)
                if line.isEmpty { line.move(to: point) } else { line.line(to: point) }
            }
            color.set()
            line.lineWidth = 2.5
            line.lineCapStyle = .round
            line.lineJoinStyle = .round
            if stroke { line.stroke() } else { line.fill() }
        }
        switch device {
        case .generic:
            shape([(13,25),(20,16),(25,21),(30,17),(35,25)], .white, stroke: true)
        case .desktop:
            shape([(24,29),(24,34)], .secondaryLabelColor, stroke: true)
            shape([(16,34),(32,34)], .secondaryLabelColor, stroke: true)
            shape([(6,23),(18,10),(24,18),(33,12),(42,23)], .white, stroke: true)
        case .laptop:
            shape([(1,30),(47,30),(43,34),(5,34)], .secondaryLabelColor)
            shape([(11,21),(20,12),(25,18),(31,14),(38,21)], .white, stroke: true)
        case .phone:
            shape([(22,31),(26,31)], .white, stroke: true)
        }
        return true
    }
}

private final class Notice: NSView {
    override func hitTest(_ point: NSPoint) -> NSView? { nil }
}

// NSAlert gives Cancel only one key equivalent. Return is the safe default here.
final class CancelOnEscape: NSView {
    override func performKeyEquivalent(with event: NSEvent) -> Bool {
        guard event.keyCode == 53, let cancel = window?.defaultButtonCell else { return false }
        cancel.performClick(nil)
        return true
    }
}

extension App {
    func configure() {
        let bar = NSMenu()
        func menu(_ title: String) -> NSMenu {
            let entry = bar.addItem(withTitle: title, action: nil, keyEquivalent: "")
            let menu = NSMenu(title: title)
            entry.submenu = menu
            return menu
        }
        menu("Lumen").addItem(withTitle: "Quit Lumen", action: #selector(NSApp.terminate(_:)), keyEquivalent: "q")
        let edit = menu("Edit")
        for (name,key,action) in [("Cut","x","cut:"),("Copy","c","copy:"),("Paste","v","paste:"),
                                  ("Select All","a","selectAll:"),("Undo","z","undo:")] {
            edit.addItem(withTitle: name, action: Selector(action), keyEquivalent: key)
        }
        let window = menu("Window")
        window.addItem(closeItem)
        window.addItem(appsItem)
        window.addItem(withTitle: "Enter Full Screen", action: #selector(NSWindow.toggleFullScreen(_:)),
                       keyEquivalent: "f").keyEquivalentModifierMask = [.command,.control]
        NSApp.mainMenu = bar
        for win in [small, sheet, stream] {
            win.delegate = self
            win.isReleasedWhenClosed = false
            win.isRestorable = false
            win.center()
        }
        small.title = "Lumen"
        small.titlebarAppearsTransparent = true
        small.contentView = home
        home.app = self
        let accessory = NSTitlebarAccessoryViewController()
        accessory.layoutAttribute = .right
        quality.isHidden = true
        (corner.edgeInsets.right, corner.spacing) = (10, 12)
        corner.frame.size = NSSize(width: 120, height: 28)
        accessory.view = corner
        stream.addTitlebarAccessoryViewController(accessory)
        (appsButton.bezelStyle, appsButton.bezelColor, appsButton.tintProminence) = (.accessoryBarAction, .linkColor, .none)
        (appsButton.target, appsItem.target) = (self, self)
        offer(apps: false)
        stream.contentView = screen
        stream.contentMinSize = NSSize(width: 400, height: 225)
        stream.acceptsMouseMovedEvents = true
        stream.collectionBehavior = .fullScreenPrimary
        stream.setFrameAutosaveName("Stream")
        behind.backgroundColor = .black
        behind.ignoresMouseEvents = true
        behind.setAccessibilityElement(false)
        NSEvent.addLocalMonitorForEvents(matching: [.flagsChanged, .keyDown, .keyUp]) { [weak self] event in
            guard let self, stream.isKeyWindow, NSApp.isActive, screen.input != nil else { return event }
            return screen.interact(input: true) { self.screen.press(event) } ? nil : event
        }
    }

    /// The button, the shortcut and its menu item are there while the desktop offers its windows.
    func offer(apps: Bool) {
        appsItem.isHidden = !apps
        screen.input?.apps = apps
        corner.views.forEach(corner.removeView)
        corner.setViews(apps ? [quality, appsButton] : [quality], in: apps ? .trailing : .leading)
        corner.frame.size.width = apps ? 120 + appsButton.fittingSize.width : 120
    }

    /// A phone has its own window: its place, its shape and three buttons below the picture. Desktops keep theirs.
    func dress(phone: Bool) {
        screen.writes = phone
        guard phone == (stream.contentView === screen) else { return }
        stream.setFrameAutosaveName("")
        stream.contentMinSize = phone ? NSSize(width: 260, height: 300) : NSSize(width: 400, height: 225)
        if phone {
            let bar = NSStackView()
            bar.distribution = .fillEqually
            for (name, symbol, key) in [("Back", "arrowtriangle.backward", 158), ("Home", "circle", 172), ("Apps", "square", 580)] {
                let button = NSButton(title: name, image: NSImage(systemSymbolName: symbol, accessibilityDescription: nil)!,
                                      target: self, action: #selector(navigate(_:)))
                button.tag = key
                button.isBordered = false
                button.refusesFirstResponder = true
                button.imagePosition = .imageLeading
                bar.addArrangedSubview(button)
            }
            let body = NSStackView()
            body.orientation = .vertical
            body.distribution = .fill
            body.spacing = 0
            stream.contentView = body
            for view in [screen, bar] {
                body.addArrangedSubview(view)
                view.widthAnchor.constraint(equalTo: body.widthAnchor).isActive = true
            }
            bar.heightAnchor.constraint(equalToConstant: 38).isActive = true
            navigation = bar.arrangedSubviews.compactMap { $0 as? NSButton }
        } else {
            screen.removeFromSuperview()
            screen.translatesAutoresizingMaskIntoConstraints = true
            stream.contentView = screen
            navigation = []
        }
        let name = phone ? "Phone" : "Stream"
        if !stream.setFrameUsingName(name) { stream.setContentSize(NSSize(width: phone ? 400 : 1280, height: phone ? 900 : 720)) }
        stream.setFrameAutosaveName(name)
    }

    func clear() {
        sheet.makeFirstResponder(nil)
        sheet.contentView?.subviews = []
        sheet.defaultButtonCell = nil
    }

    @discardableResult
    func label(_ text: String, y: CGFloat, size: CGFloat = 17, color: NSColor = .labelColor) -> NSTextField {
        let line = NSTextField(labelWithString: text)
        line.frame = NSRect(x: 22, y: y, width: 366, height: size + 7)
        line.font = .systemFont(ofSize: size, weight: size == 12 ? .regular : .semibold)
        line.alignment = .center
        line.textColor = color
        if size == 17 && line.intrinsicContentSize.width > line.frame.width {
            line.font = .systemFont(ofSize: 14, weight: .semibold)
            line.usesSingleLineMode = false
            line.cell?.wraps = true
            line.lineBreakMode = .byCharWrapping
            line.maximumNumberOfLines = 3
            line.preferredMaxLayoutWidth = line.frame.width
            let height = min(56, line.intrinsicContentSize.height)
            line.frame = line.frame.insetBy(dx: 0, dy: (line.frame.height - height) / 2)
        }
        line.toolTip = text
        sheet.contentView?.addSubview(line)
        return line
    }

    func buttons(_ title: String?, _ action: Selector? = nil, cancel: Bool = true, candidate: Candidate? = nil, key: Bool = false) {
        let bar = NSStackView()
        bar.spacing = 9
        if cancel {
            let back = NSButton(title: "Cancel", target: self, action: #selector(self.cancel))
            back.keyEquivalent = "\u{1b}"
            bar.addArrangedSubview(back)
        }
        if let title {
            let primary = NSButton(title: title, target: self, action: action)
            primary.cell?.representedObject = candidate
            if candidate == nil || key {
                primary.keyEquivalent = "\r"
            } else {
                primary.bezelColor = .controlAccentColor
            }
            bar.addArrangedSubview(primary)
            if action == nil {
                bar.detachesHiddenViews = false
                primary.isHidden = true
            }
        }
        for case let button as NSButton in bar.arrangedSubviews {
            button.controlSize = .large
            button.widthAnchor.constraint(greaterThanOrEqualToConstant: 84).isActive = true
        }
        let size = bar.fittingSize
        bar.frame = NSRect(x: 205 - size.width / 2, y: 19, width: size.width, height: size.height)
        sheet.contentView?.addSubview(bar)
    }

    private func heading(_ title: String, detail: String) {
        let line = label(title, y: 102)
        label(detail, y: line.frame.minY - 23, size: 12, color: .secondaryLabelColor)
    }

    private func desktop(_ title: String, detail: String) {
        let icon = NSImageView(image: mark())
        icon.frame = NSRect(x: 181, y: 147, width: 48, height: 36)
        sheet.contentView?.addSubview(icon)
        heading(title, detail: detail)
    }

    func pending(_ title: String, detail: String = "", cancel: Bool = true) {
        clear()
        let spinner = NSProgressIndicator(frame: NSRect(x: 193, y: 148, width: 24, height: 24))
        spinner.style = .spinning
        spinner.startAnimation(nil)
        sheet.contentView?.addSubview(spinner)
        heading(title, detail: detail)
        if cancel { buttons(nil) }
    }

    func remoteChoice(_ candidate: Candidate, replacing: Bool) {
        clear()
        let title = label("Approve pairing with \(candidate.name)", y: 144)
        if title.frame.height <= 24 {
            title.frame.origin.y = 121
            let icon = NSImageView(image: mark())
            icon.frame = NSRect(x: 181, y: 151, width: 48, height: 36)
            sheet.contentView?.addSubview(icon)
        }
        let top = title.frame.minY - 22
        label("Click Allow on the desktop or use this Mac’s SSH access.",
              y: top, size: 12, color: .secondaryLabelColor)
        let scope = replacing ? "This Mac will replace the paired device and gain control, audio and clipboard access."
                              : "This Mac can view and control the desktop, hear audio and sync clipboard text."
        let line = label(scope, y: top - 37, size: 12, color: replacing ? .systemRed : .secondaryLabelColor)
        line.usesSingleLineMode = false
        line.cell?.wraps = true
        line.frame.size.height = 33
        buttons("Approve from This Mac", #selector(approve(_:)), candidate: candidate)
    }

    func remoteFailure(_ candidate: Candidate, trust: Bool) {
        clear()
        if trust {
            label("Can’t verify \(candidate.name) over SSH", y: 135)
            label("You can still approve on the desktop.", y: 87, size: 12, color: .secondaryLabelColor)
            buttons(nil)
        } else {
            label("Remote approval unavailable", y: 146)
            label("Click Allow on the desktop or run lumen pair there.", y: 108, size: 12, color: .secondaryLabelColor)
            buttons("Try Again", #selector(approve(_:)), candidate: candidate)
        }
    }

    /// A dimmed, greyed overlay with Disconnect, or a passing notice at the top of the stream.
    func banner(_ text: String, detail: NSTextField? = nil, symbol: String? = nil, dim: Bool) -> NSView {
        let backdrop = dim ? NSView(frame: screen.bounds) : Notice(frame: screen.bounds)
        backdrop.autoresizingMask = [.width, .height]
        backdrop.wantsLayer = true
        if dim {
            backdrop.layerUsesCoreImageFilters = true
            backdrop.layer?.backgroundColor = NSColor.black.withAlphaComponent(0.44).cgColor
            let grey = CALayer()
            grey.frame = backdrop.bounds
            grey.autoresizingMask = [.layerWidthSizable, .layerHeightSizable]
            grey.backgroundColor = NSColor.gray.cgColor
            grey.compositingFilter = CIFilter(name: "CISaturationBlendMode")
            backdrop.layer?.addSublayer(grey)
        }
        let bar = NSStackView()
        bar.appearance = NSAppearance(named: .darkAqua)
        bar.wantsLayer = true
        bar.layer?.backgroundColor = NSColor(white: 0.12, alpha: 0.93).cgColor
        bar.layer?.cornerRadius = 12
        bar.spacing = 12
        bar.edgeInsets = NSEdgeInsets(top: 14, left: 16, bottom: 14, right: 16)
        if dim {
            let spinner = NSProgressIndicator()
            spinner.controlSize = .small
            spinner.style = .spinning
            spinner.startAnimation(nil)
            bar.addArrangedSubview(spinner)
        } else if let symbol {
            let icon = NSImageView(image: NSImage(systemSymbolName: symbol, accessibilityDescription: nil)!)
            icon.contentTintColor = .white
            bar.addArrangedSubview(icon)
        }
        let title = NSTextField(labelWithString: text)
        title.lineBreakMode = .byTruncatingTail
        title.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        let lines = NSStackView(views: [title] + (detail.map { [$0] } ?? []))
        lines.orientation = .vertical
        lines.alignment = .leading
        lines.spacing = 2
        detail?.font = .systemFont(ofSize: 12)
        detail?.textColor = .secondaryLabelColor
        title.font = .systemFont(ofSize: 14, weight: .medium)
        bar.addArrangedSubview(lines)
        if dim { bar.addArrangedSubview(NSButton(title: "Disconnect", target: self, action: #selector(cancel))) }
        screen.addSubview(backdrop)
        backdrop.addSubview(bar)
        bar.translatesAutoresizingMaskIntoConstraints = false
        bar.centerXAnchor.constraint(equalTo: backdrop.centerXAnchor).isActive = true
        bar.widthAnchor.constraint(lessThanOrEqualTo: backdrop.widthAnchor, constant: -24).isActive = true
        if dim { bar.centerYAnchor.constraint(equalTo: backdrop.centerYAnchor).isActive = true }
        else { bar.topAnchor.constraint(equalTo: backdrop.topAnchor, constant: 20).isActive = true }
        return backdrop
    }
}
