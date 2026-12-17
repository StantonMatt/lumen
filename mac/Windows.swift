import AppKit

private func mark(display: Bool) -> NSImage {
    let size = display ? CGSize(width: 48, height: 36) : CGSize(width: 52, height: 52)
    return NSImage(size: size, flipped: true) { _ in
        let radius: CGFloat = display ? 4 : 13
        let rect = CGRect(x: 1, y: 1, width: size.width - 2, height: display ? 28 : 50)
        let path = NSBezierPath(roundedRect: rect, xRadius: radius, yRadius: radius)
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
        if display {
            shape([(24,29),(24,34)], .secondaryLabelColor, stroke: true)
            shape([(16,34),(32,34)], .secondaryLabelColor, stroke: true)
            shape([(6,23),(18,10),(24,18),(33,12),(42,23)], .white, stroke: true)
        } else {
            shape([(14,12),(14,40),(39,40),(39,34),(20,34),(20,12)], .white)
            shape([(24,30),(39,13),(39,30)], NSColor(srgbRed: 0.77, green: 1, blue: 0.95, alpha: 1))
        }
        return true
    }
}

private final class Notice: NSView {
    override func hitTest(_ point: NSPoint) -> NSView? { nil }
}

extension App {
    func configure() {
        NSApp.applicationIconImage = mark(display: false)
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
        window.addItem(withTitle: "Close", action: #selector(NSWindow.performClose(_:)), keyEquivalent: "w")
        window.addItem(withTitle: "Enter Full Screen", action: #selector(NSWindow.toggleFullScreen(_:)),
                       keyEquivalent: "f").keyEquivalentModifierMask = [.command,.control]
        NSApp.mainMenu = bar
        for win in [small, stream] {
            win.delegate = self
            win.isReleasedWhenClosed = false
            win.isRestorable = false
            win.center()
        }
        small.title = "Lumen"
        small.titlebarAppearsTransparent = true
        let accessory = NSTitlebarAccessoryViewController()
        accessory.layoutAttribute = .right
        more.target = self
        more.action = #selector(options)
        more.isBordered = false
        more.title = "•••"
        more.setAccessibilityLabel("Desktop options")
        accessory.view = more
        small.addTitlebarAccessoryViewController(accessory)
        primary.widthAnchor.constraint(greaterThanOrEqualToConstant: 84).isActive = true
        field.placeholderString = "Tailscale name or IP address"
        field.bezelStyle = .roundedBezel
        field.controlSize = .large
        field.usesSingleLineMode = true
        field.cell?.isScrollable = true
        field.delegate = self
        field.target = self
        field.action = #selector(pair)
        stream.contentView = screen
        stream.contentMinSize = NSSize(width: 400, height: 225)
        stream.acceptsMouseMovedEvents = true
        stream.collectionBehavior = .fullScreenPrimary
        stream.setFrameAutosaveName("Stream")
        NSEvent.addLocalMonitorForEvents(matching: [.flagsChanged, .keyDown, .keyUp]) { [weak self] event in
            guard let self, stream.isKeyWindow, NSApp.isActive, let input = screen.input else { return event }
            return input.key(event.type, event.keyCode, event.modifierFlags,
                             repeatKey: event.type == .keyDown && event.isARepeat) ? nil : event
        }
    }

    @objc private func options() {
        let menu = NSMenu()
        menu.addItem(withTitle: "Pair Again…", action: #selector(replace), keyEquivalent: "").target = self
        menu.addItem(withTitle: "Forget Desktop…", action: #selector(forget), keyEquivalent: "").target = self
        menu.popUp(positioning: nil, at: .zero, in: more)
    }

    func clear(menu: Bool = false) {
        small.makeFirstResponder(nil)
        small.contentView?.subviews = []
        more.isHidden = !menu
        small.defaultButtonCell = nil
    }

    @discardableResult
    func label(_ text: String, y: CGFloat, size: CGFloat = 17, color: NSColor = .labelColor) -> NSTextField {
        let line = NSTextField(labelWithString: text)
        line.frame = NSRect(x: 22, y: y, width: 366, height: size + 7)
        line.font = .systemFont(ofSize: size, weight: size == 12 ? .regular : .semibold)
        line.alignment = .center
        line.textColor = color
        line.lineBreakMode = .byTruncatingMiddle
        line.toolTip = text
        small.contentView?.addSubview(line)
        return line
    }

    func buttons(_ title: String?, _ action: Selector? = nil, cancel: Bool = true) {
        let bar = NSStackView()
        bar.spacing = 9
        if cancel {
            let back = NSButton(title: "Cancel", target: self, action: #selector(self.cancel))
            back.keyEquivalent = "\u{1b}"
            bar.addArrangedSubview(back)
        }
        if let title {
            primary.title = title
            primary.target = self
            primary.action = action
            primary.isEnabled = true
            primary.keyEquivalent = "\r"
            bar.addArrangedSubview(primary)
        }
        for case let button as NSButton in bar.arrangedSubviews {
            button.controlSize = .large
            if button !== primary { button.widthAnchor.constraint(greaterThanOrEqualToConstant: 84).isActive = true }
        }
        let size = bar.fittingSize
        bar.frame = NSRect(x: 205 - size.width / 2, y: 19, width: size.width, height: size.height)
        small.contentView?.addSubview(bar)
    }

    func entry(_ reason: String? = nil) {
        clear()
        let logo = NSImageView(image: mark(display: false))
        logo.frame = NSRect(x: 181, y: 143, width: 48, height: 48)
        small.contentView?.addSubview(logo)
        if let reason { label(reason, y: 112, size: 13, color: .systemRed) }
        else { label("Add a desktop", y: 111) }
        field.frame = NSRect(x: 22, y: 68, width: 366, height: 33)
        small.contentView?.addSubview(field)
        buttons(reason == nil && saved == nil ? "Pair" : "Pair Again", #selector(pair), cancel: saved != nil)
        primary.isEnabled = validAddress(address)
        small.makeFirstResponder(field)
    }

    func home() {
        guard let saved else { entry(); return }
        clear(menu: true)
        let icon = NSImageView(image: mark(display: true))
        icon.frame = NSRect(x: 181, y: 140, width: 48, height: 36)
        small.contentView?.addSubview(icon)
        label(saved.address, y: 102)
        label(UserDefaults.standard.string(forKey: "Display") ?? "", y: 78, size: 12, color: .secondaryLabelColor)
        buttons("Connect", #selector(connect), cancel: false)
    }

    func pending(_ name: String) {
        clear()
        let spinner = NSProgressIndicator(frame: NSRect(x: 193, y: 132, width: 24, height: 24))
        spinner.style = .spinning
        spinner.startAnimation(nil)
        small.contentView?.addSubview(spinner)
        label("Connecting to \(name)…", y: 90)
        buttons(nil)
    }

    func comparison(_ code: String) {
        clear()
        label("Pair with \(address)", y: 157)
        let digits = label("\(code.prefix(3)) \(code.suffix(3))", y: 110, size: 29)
        digits.font = .monospacedDigitSystemFont(ofSize: 29, weight: .semibold)
        label("Run lumen pair on the desktop.", y: 88, size: 12, color: .secondaryLabelColor)
        label("Approve only if the codes match.", y: 71, size: 12, color: .secondaryLabelColor)
        buttons("Codes Match", #selector(approve))
    }

    func banner(_ text: String, dim: Bool) -> NSView {
        let backdrop = dim ? NSView(frame: screen.bounds) : Notice(frame: screen.bounds)
        backdrop.autoresizingMask = [.width, .height]
        backdrop.wantsLayer = true
        backdrop.layer?.backgroundColor = dim ? NSColor.black.withAlphaComponent(0.44).cgColor : nil
        let bar = NSStackView()
        bar.appearance = NSAppearance(named: .darkAqua)
        bar.wantsLayer = true
        bar.layer?.backgroundColor = NSColor(white: 0.12, alpha: 0.93).cgColor
        bar.layer?.cornerRadius = 12
        bar.edgeInsets = NSEdgeInsets(top: 14, left: 16, bottom: 14, right: 16)
        if dim {
            let spinner = NSProgressIndicator()
            spinner.controlSize = .small
            spinner.style = .spinning
            spinner.startAnimation(nil)
            bar.addArrangedSubview(spinner)
        }
        bar.addArrangedSubview(NSTextField(labelWithString: text))
        if dim { bar.addArrangedSubview(NSButton(title: "Disconnect", target: self, action: #selector(cancel))) }
        screen.addSubview(backdrop)
        backdrop.addSubview(bar)
        bar.translatesAutoresizingMaskIntoConstraints = false
        bar.centerXAnchor.constraint(equalTo: backdrop.centerXAnchor).isActive = true
        if dim { bar.centerYAnchor.constraint(equalTo: backdrop.centerYAnchor).isActive = true }
        else { bar.topAnchor.constraint(equalTo: backdrop.topAnchor, constant: 20).isActive = true }
        return backdrop
    }
}
