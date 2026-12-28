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

/// Two devices and the lock between them, 180 by 41 points.
func link(_ left: DeviceIcon, _ right: DeviceIcon) -> NSView {
    let view = Flipped(frame: NSRect(x: 0, y: 0, width: 180, height: 41))
    for (icon, x) in [(left, 0), (right, 126)] {
        let image = NSImageView(image: mark(icon))
        image.frame = NSRect(x: CGFloat(x), y: 0, width: 54, height: 41)
        image.imageScaling = .scaleProportionallyUpOrDown
        view.addSubview(image)
    }
    let lock = NSImageView(image: NSImage(systemSymbolName: "lock.fill", accessibilityDescription: nil)!)
    lock.contentTintColor = .secondaryLabelColor
    lock.frame = NSRect(x: 82, y: 13, width: 16, height: 16)
    view.addSubview(lock)
    for x in [63, 69, 75, 103, 109, 115] {
        let dot = NSImageView(image: NSImage(systemSymbolName: "circle.fill", accessibilityDescription: nil)!.withSymbolConfiguration(.init(pointSize: 2, weight: .regular))!)
        dot.contentTintColor = .secondaryLabelColor
        dot.frame = NSRect(x: CGFloat(x), y: 19, width: 3, height: 3)
        view.addSubview(dot)
    }
    return view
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
        home.app = self // Before the windows get their delegate: a saved height draws the list at once.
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
        // Only the user changes its height. What comes and goes has its place in the list.
        (small.contentMinSize, small.contentMaxSize) = (NSSize(width: 580, height: 300), NSSize(width: 580, height: 2000))
        small.collectionBehavior = .fullScreenNone
        small.setFrameAutosaveName("Home")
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
        NotificationCenter.default.addObserver(forName: NSWindow.didBecomeKeyNotification, object: nil, queue: nil) { [weak self] note in
            if (note.object as? NSWindow)?.isSheet == true { self?.settled.again() }
        }
        NSEvent.addLocalMonitorForEvents(matching: [.leftMouseDown, .keyDown]) { [weak self] event in
            event.window?.isSheet == true && self?.settled.takes(event) == false ? nil : event
        }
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
                button.imageHugsTitle = true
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

    /// Every step of pairing in the same frame: devices, title, sentence, then the digits or what the device may do, then two
    /// buttons. Only the words change. A step that offers nothing to confirm yet shows the button that will come, still grey.
    func page(_ candidate: Candidate, _ title: String, _ detail: String, problem: String? = nil, digits: String? = nil, scope: String? = nil, warning: Bool = false,
              busy: Bool = false, cancel: Bool = true, _ name: String? = "Codes match", _ action: Selector? = nil, key: Bool = false) {
        settled.again() // The button in this place means something else now.
        sheet.makeFirstResponder(nil)
        sheet.defaultButtonCell = nil
        let view = Flipped(frame: NSRect(x: 0, y: 0, width: 380, height: 264))
        /// All of it, whatever the name: smaller until it fits.
        func text(_ value: NSMutableAttributedString, _ y: CGFloat, _ height: CGFloat) {
            let line = NSTextField(wrappingLabelWithString: "")
            line.alignment = .center
            line.preferredMaxLayoutWidth = 336
            line.attributedStringValue = value
            while line.intrinsicContentSize.height > height, let font = value.attribute(.font, at: 0, effectiveRange: nil) as? NSFont, font.pointSize > 9 {
                value.enumerateAttribute(.font, in: NSRange(location: 0, length: value.length)) { old, range, _ in
                    let old = old as! NSFont
                    value.addAttribute(.font, value: old.withSize(old.pointSize - 1), range: range)
                }
                line.attributedStringValue = value
            }
            let need = min(height, line.intrinsicContentSize.height)
            line.frame = NSRect(x: 22, y: y + ((height - need) / 2).rounded(), width: 336, height: need)
            line.toolTip = value.string
            view.addSubview(line)
        }
        func styled(_ string: String, _ font: NSFont, _ color: NSColor, _ wrap: NSLineBreakMode = .byWordWrapping) -> NSMutableAttributedString {
            let style = NSMutableParagraphStyle()
            (style.lineBreakMode, style.alignment) = (wrap, .center)
            return NSMutableAttributedString(string: string, attributes: [.font: font, .foregroundColor: color, .paragraphStyle: style])
        }
        let link = link(.laptop, candidate.phone ? .phone : .desktop)
        link.frame.origin = NSPoint(x: 100, y: 18)
        view.addSubview(link)
        text(styled(title, .systemFont(ofSize: 16, weight: .semibold), .labelColor, .byCharWrapping), 64, 40)
        let words = styled(problem.map { $0 + (detail.isEmpty ? "" : "\n") } ?? "", .systemFont(ofSize: 13, weight: .semibold), .systemRed)
        words.append(styled(detail, .systemFont(ofSize: 13), .secondaryLabelColor))
        text(words, 104, 36)
        if let digits { text(styled("\(digits.prefix(3)) \(digits.suffix(3))", .monospacedSystemFont(ofSize: 36, weight: .semibold), .labelColor), 148, 46) }
        if let scope { text(styled(scope, .systemFont(ofSize: 12), warning ? .systemRed : .secondaryLabelColor), 148, 46) }
        if busy {
            let spinner = NSProgressIndicator(frame: NSRect(x: 178, y: 159, width: 24, height: 24))
            spinner.style = .spinning
            spinner.startAnimation(nil)
            view.addSubview(spinner)
        }
        let back = NSButton(title: "Cancel", target: self, action: #selector(self.cancel))
        back.keyEquivalent = "\u{1b}"
        back.isEnabled = cancel
        let next = NSButton(title: name ?? "", target: self, action: action)
        next.cell?.representedObject = candidate
        (next.isEnabled, next.isHidden) = (action != nil, name == nil)
        // Return confirms only a retry.
        if key { next.keyEquivalent = "\r" } else if action != nil { next.bezelColor = .controlAccentColor }
        for (button, x) in [(back, 22), (next, 195)] {
            button.controlSize = .large
            button.frame = NSRect(x: CGFloat(x), y: 214, width: 163, height: 32)
            view.addSubview(button)
        }
        sheet.contentView = view
    }

    func remoteChoice(_ candidate: Candidate, replacing: Bool) {
        let scope = replacing ? "This Mac will replace the paired device and gain control, audio and clipboard access."
                              : "This Mac can view and control the desktop, hear audio and sync clipboard text."
        page(candidate, "Approve pairing with \(candidate.name)", "Click Allow on the desktop or use this Mac’s SSH access.",
             scope: scope, warning: replacing, "Approve from This Mac", #selector(approve(_:)))
    }

    func remoteFailure(_ candidate: Candidate, trust: Bool) {
        if trust { page(candidate, "Can’t verify \(candidate.name) over SSH", "You can still approve on the desktop.", nil) }
        else {
            page(candidate, "Remote approval unavailable", "Click Allow on the desktop or run lumen pair there.",
                 "Try Again", #selector(approve(_:)))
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
