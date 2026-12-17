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

private final class Rows: NSView {
    override var isFlipped: Bool { true }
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
        menu.addItem(withTitle: "Pair Again…", action: #selector(discover), keyEquivalent: "").target = self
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
        small.contentView?.addSubview(line)
        return line
    }

    func buttons(_ title: String?, _ action: Selector? = nil, cancel: Bool = true, candidate: Candidate? = nil) {
        let bar = NSStackView()
        bar.spacing = 9
        if cancel {
            let back = NSButton(title: "Cancel", target: self, action: #selector(self.cancel))
            back.keyEquivalent = "\u{1b}"
            bar.addArrangedSubview(back)
        }
        if let title {
            let primary = NSButton(title: title, target: self, action: action)
            if let candidate {
                primary.cell?.representedObject = candidate
                primary.bezelColor = .controlAccentColor
            } else {
                primary.keyEquivalent = "\r"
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
        small.contentView?.addSubview(bar)
    }

    private func heading(_ title: String, detail: String) {
        let line = label(title, y: 102)
        label(detail, y: line.frame.minY - 23, size: 12, color: .secondaryLabelColor)
    }

    private func desktop(_ title: String, detail: String) {
        let icon = NSImageView(image: mark(display: true))
        icon.frame = NSRect(x: 181, y: 147, width: 48, height: 36)
        small.contentView?.addSubview(icon)
        heading(title, detail: detail)
    }

    func choose(_ choices: [Candidate]) {
        clear()
        let notice = "Shares clipboard text while connected."
        if choices.count == 1, let candidate = choices.first {
            desktop("Pair with \(candidate.name)?", detail: notice)
            buttons("Pair", #selector(pair(_:)), candidate: candidate)
            return
        }
        label("Choose a desktop", y: 164)
        label(notice, y: 142, size: 12, color: .secondaryLabelColor)
        let bottom: CGFloat = saved == nil ? 20 : 60
        if saved != nil { buttons(nil) }
        let scroll = NSScrollView(frame: NSRect(x: 22, y: bottom, width: 366, height: 132 - bottom))
        scroll.hasVerticalScroller = true
        scroll.autohidesScrollers = true
        scroll.backgroundColor = .controlBackgroundColor
        scroll.wantsLayer = true
        scroll.layer?.cornerRadius = 9
        let rows = Rows()
        let width = scroll.contentSize.width
        var y: CGFloat = 0
        for choice in choices {
            let name = NSTextField(wrappingLabelWithString: choice.name)
            name.font = .systemFont(ofSize: 13, weight: .medium)
            name.lineBreakMode = .byCharWrapping
            name.preferredMaxLayoutWidth = width - 92
            let height = name.intrinsicContentSize.height
            let row = NSButton(title: "", target: self, action: #selector(pair(_:)))
            row.frame = NSRect(x: 0, y: y, width: width, height: max(35, height + 12))
            row.isBordered = false
            row.cell?.representedObject = choice
            row.setAccessibilityLabel(choice.name)
            let content = Notice(frame: row.bounds)
            let mid = row.bounds.midY
            let icon = NSImageView(image: mark(display: true))
            icon.frame = NSRect(x: 10, y: mid - 10, width: 25, height: 19)
            name.frame = NSRect(x: 46, y: mid - height / 2, width: name.preferredMaxLayoutWidth, height: height)
            let arrow = NSImageView(image: NSImage(systemSymbolName: "chevron.right", accessibilityDescription: nil)!)
            arrow.frame = NSRect(x: width - 36, y: mid - 7, width: 12, height: 14)
            arrow.contentTintColor = .secondaryLabelColor
            content.subviews = [icon, name, arrow]
            row.addSubview(content)
            rows.addSubview(row)
            y += row.frame.height
            if choice.token != choices.last?.token {
                let divider = NSBox(frame: NSRect(x: 0, y: y, width: width, height: 1))
                divider.boxType = .separator
                rows.addSubview(divider)
                y += 1
            }
        }
        rows.frame.size = NSSize(width: width, height: y)
        if y < scroll.frame.height {
            scroll.frame.origin.y += (scroll.frame.height - y) / 2
            scroll.frame.size.height = y
        }
        scroll.documentView = rows
        small.contentView?.addSubview(scroll)
    }

    func home(_ saved: Desktop) {
        clear(menu: true)
        desktop(saved.address, detail: UserDefaults.standard.string(forKey: "Display") ?? "")
        buttons("Connect", #selector(connect), cancel: false)
    }

    func searching(offline: Bool) {
        pending(offline ? "Connect to Tailscale" : "Start Lumen on your desktop",
                detail: "Looking for desktops on Tailscale…", cancel: saved != nil)
    }

    func pending(_ title: String, detail: String = "", cancel: Bool = true) {
        clear()
        let spinner = NSProgressIndicator(frame: NSRect(x: 193, y: 148, width: 24, height: 24))
        spinner.style = .spinning
        spinner.startAnimation(nil)
        small.contentView?.addSubview(spinner)
        heading(title, detail: detail)
        if cancel { buttons(nil) }
    }

    func remoteChoice(_ candidate: Candidate, replacing: Bool) {
        clear()
        let title = label("Approve pairing with \(candidate.name)", y: 144)
        if title.frame.height <= 24 {
            title.frame.origin.y = 121
            let icon = NSImageView(image: mark(display: true))
            icon.frame = NSRect(x: 181, y: 151, width: 48, height: 36)
            small.contentView?.addSubview(icon)
        }
        let top = title.frame.minY - 22
        label("Click Allow on the desktop or use this Mac’s SSH access.",
              y: top, size: 12, color: .secondaryLabelColor)
        let scope = replacing ? "This Mac will replace the paired Mac and gain control, audio and clipboard access."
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
            label("To use Moonlight, cancel pairing first.", y: 82, size: 12, color: .secondaryLabelColor)
            buttons("Try Again", #selector(approve(_:)), candidate: candidate)
        }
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
