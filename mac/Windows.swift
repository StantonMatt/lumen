import AppKit

/// Two devices and the lock between them, 180 by 41 points. This Mac is on the left while it asks, on the right while it is asked.
/// Before there is one to pair with, [other] says how it looks. While this Mac searches, the dots light up one after the other.
func link(_ left: DeviceIcon, _ right: DeviceIcon, viewing: Bool = true, other: Look? = nil) -> NSView {
    let view = Flipped(frame: NSRect(x: 0, y: 0, width: 180, height: 41))
    for (icon, x) in [(left, 0), (right, 126)] {
        let image = NSImageView(image: mark(icon, x == 0 ? .lit : other ?? .lit, here: (x == 0) == viewing))
        image.frame = NSRect(x: CGFloat(x), y: 0, width: 54, height: 41)
        image.imageScaling = .scaleProportionallyUpOrDown
        view.addSubview(image)
    }
    let lock = NSImageView(image: NSImage(systemSymbolName: "lock.fill", accessibilityDescription: nil)!)
    lock.contentTintColor = .secondaryLabelColor
    lock.frame = NSRect(x: 82, y: 13, width: 16, height: 16)
    if other == nil { view.addSubview(lock) }
    let now = CACurrentMediaTime()
    let dots: [CGFloat] = other == nil ? [63, 69, 75, 103, 109, 115] : [65, 77, 89, 101, 113]
    for (i, x) in dots.enumerated() {
        let dot = NSImageView(image: NSImage(systemSymbolName: "circle.fill", accessibilityDescription: nil)!.withSymbolConfiguration(.init(pointSize: 2, weight: .regular))!)
        dot.contentTintColor = .secondaryLabelColor
        dot.frame = NSRect(x: x, y: 19, width: 3, height: 3)
        if other == .found, !NSWorkspace.shared.accessibilityDisplayShouldReduceMotion {
            dot.wantsLayer = true
            let wave = CAKeyframeAnimation(keyPath: "opacity")
            (wave.values, wave.keyTimes, wave.duration, wave.repeatCount) = ([0.3, 1, 0.3, 0.3], [0, 0.15, 0.4, 1], 1.5, .infinity)
            wave.beginTime = now - now.truncatingRemainder(dividingBy: 1.5) - 1.5 + Double(i) * 0.15 // Goes on in a new list.
            dot.layer?.add(wave, forKey: nil)
        }
        view.addSubview(dot)
    }
    return view
}

/// Names break at their hyphens, and inside a word only if a part of the name fills a line by itself.
func wrapping(_ name: String) -> NSLineBreakMode {
    name.split(separator: "-").contains { $0.count > 28 } ? .byCharWrapping : .byWordWrapping
}

/// Every step of pairing in the same frame, on both sides: devices, title, sentence, then the digits or what the device may do,
/// then two buttons. Only the words change. A step that offers nothing to confirm yet shows the button that will come, still grey.
func pairingPage(_ link: NSView, _ name: String, _ title: String, _ detail: String, problem: String? = nil, digits: String? = nil, remaining: NSTextField? = nil,
                 scope: String? = nil, warning: Bool = false, busy: Bool = false, _ back: NSButton, _ next: NSButton) -> NSView {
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
    link.frame.origin = NSPoint(x: 100, y: 18)
    view.addSubview(link)
    text(styled(title, .systemFont(ofSize: 16, weight: .semibold), .labelColor, wrapping(name)), 64, 40)
    let words = styled(problem.map { $0 + (detail.isEmpty ? "" : "\n") } ?? "", .systemFont(ofSize: 13, weight: .semibold), .systemRed)
    words.append(styled(detail, .systemFont(ofSize: 13), .secondaryLabelColor))
    text(words, 104, 36)
    if let digits { text(styled("\(digits.prefix(3)) \(digits.suffix(3))", .monospacedSystemFont(ofSize: 36, weight: .semibold), .labelColor), 148, 46) }
    if let remaining {
        (remaining.font, remaining.textColor, remaining.alignment) = (.monospacedDigitSystemFont(ofSize: 13, weight: .regular), .secondaryLabelColor, .right)
        remaining.toolTip = "Time left"
        remaining.setAccessibilityLabel("Time left")
        remaining.frame = NSRect(x: 298, y: 163, width: 60, height: 17)
        view.addSubview(remaining)
    }
    if let scope { text(styled(scope, .systemFont(ofSize: 12), warning ? .systemRed : .secondaryLabelColor), 148, 46) }
    if busy {
        let spinner = NSProgressIndicator(frame: NSRect(x: 178, y: 159, width: 24, height: 24))
        spinner.style = .spinning
        spinner.startAnimation(nil)
        view.addSubview(spinner)
    }
    for (button, x) in [(back, 22), (next, 195)] {
        button.controlSize = .large
        button.frame = NSRect(x: CGFloat(x), y: 214, width: 163, height: 32)
        view.addSubview(button)
    }
    return view
}

private final class Notice: NSView {
    override func hitTest(_ point: NSPoint) -> NSView? { nil }
}

/// What to say when Tailscale doesn't answer, and the button that helps. Homebrew's Tailscale has no app to open.
func tailscaleHelp(app: Bool, command: Bool) -> (title: String, detail: String, button: String?) {
    if app { return ("Tailscale is off", "", "Open Tailscale") }
    return command ? ("Tailscale is off", "Run “tailscale up” in Terminal.", nil) : ("Lumen needs Tailscale", "", "Get Tailscale")
}

func clock(until end: Date) -> String {
    let left = max(0, Int(end.timeIntervalSinceNow.rounded(.up)))
    return String(format: "%d:%02d", left / 60, left % 60)
}

/// Cancel is the button for Return and Escape.
func question(_ title: String, _ detail: String, _ action: String, over window: NSWindow, _ confirmed: @escaping () -> Void) -> NSWindow {
    let alert = NSAlert()
    (alert.messageText, alert.informativeText) = (title, detail)
    alert.addButton(withTitle: "Cancel").keyEquivalent = "\r"
    alert.addButton(withTitle: action).hasDestructiveAction = true
    alert.window.contentView?.addSubview(CancelOnEscape())
    alert.beginSheetModal(for: window) { if $0 == .alertSecondButtonReturn { confirmed() } }
    return alert.window
}

/// A line above everything for a few seconds, also over a full screen. It takes no click and no focus.
final class Note: NSPanel {
    init(_ words: String) {
        let icon = NSImageView(image: NSApp.applicationIconImage), text = NSTextField(labelWithString: words)
        text.font = .systemFont(ofSize: 13, weight: .semibold)
        icon.widthAnchor.constraint(equalToConstant: 24).isActive = true
        icon.heightAnchor.constraint(equalToConstant: 24).isActive = true
        let line = NSStackView(views: [icon, text])
        (line.spacing, line.edgeInsets) = (10, NSEdgeInsets(top: 10, left: 12, bottom: 10, right: 18))
        let back = NSVisualEffectView(frame: NSRect(origin: .zero, size: line.fittingSize))
        (back.material, back.state) = (.popover, .active)
        super.init(contentRect: back.frame, styleMask: [.borderless, .nonactivatingPanel], backing: .buffered, defer: false)
        let round = NSImage(size: NSSize(width: 29, height: 29), flipped: false) { NSBezierPath(roundedRect: $0, xRadius: 14, yRadius: 14).fill(); return true }
        (round.capInsets, round.resizingMode) = (NSEdgeInsets(top: 14, left: 14, bottom: 14, right: 14), .stretch)
        back.maskImage = round
        line.frame = back.bounds
        back.addSubview(line)
        contentView = back
        (isOpaque, backgroundColor, level) = (false, .clear, .statusBar)
        collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary, .stationary, .ignoresCycle]
        (ignoresMouseEvents, hidesOnDeactivate, canHide, isReleasedWhenClosed) = (true, false, false, false)
        sharingType = .none
    }

    /// Its top edge in the middle of this line, whole on that screen.
    func show(under top: NSPoint, on screen: NSScreen) {
        let room = screen.frame.insetBy(dx: 10, dy: 0)
        setFrameOrigin(NSPoint(x: max(room.minX, min(room.maxX - frame.width, top.x - frame.width / 2)).rounded(), y: top.y - frame.height))
        orderFrontRegardless()
        announce((contentView?.subviews.first as? NSStackView)?.views.compactMap { ($0 as? NSTextField)?.stringValue }.first ?? "")
        DispatchQueue.main.asyncAfter(deadline: .now() + 5) { // This keeps it until then.
            NSAnimationContext.runAnimationGroup({ $0.duration = 0.3; self.animator().alphaValue = 0 }) { self.orderOut(nil) }
        }
    }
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
        let own = menu("Lumen") // While a stream has the keyboard, all but ⌘Q go to the other computer.
        own.addItem(withTitle: "About Lumen", action: #selector(NSApp.orderFrontStandardAboutPanel(_:)), keyEquivalent: "")
        own.addItem(.separator())
        own.addItem(withTitle: "Hide Lumen", action: #selector(NSApp.hide(_:)), keyEquivalent: "h")
        own.addItem(.separator())
        leaveItem.target = self
        own.addItem(leaveItem)
        let edit = menu("Edit")
        for (name,key,action) in [("Cut","x","cut:"),("Copy","c","copy:"),("Paste","v","paste:"),
                                  ("Select All","a","selectAll:"),("Undo","z","undo:")] {
            edit.addItem(withTitle: name, action: Selector(action), keyEquivalent: key)
        }
        let window = menu("Window")
        window.addItem(closeItem)
        window.addItem(appsItem)
        window.addItem(withTitle: "Minimize", action: #selector(NSWindow.performMiniaturize(_:)), keyEquivalent: "m")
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
        let left = NSTitlebarAccessoryViewController()
        left.layoutAttribute = .leading
        portrait.imageScaling = .scaleProportionallyDown
        portrait.widthAnchor.constraint(equalToConstant: 26).isActive = true
        portrait.heightAnchor.constraint(equalToConstant: 20).isActive = true
        heading.font = .titleBarFont(ofSize: 0)
        heading.lineBreakMode = .byTruncatingMiddle
        heading.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        (watching.font, watching.textColor, watching.isHidden) = (.titleBarFont(ofSize: 0), .secondaryLabelColor, true)
        let line = NSStackView(views: [portrait, heading, watching])
        (line.spacing, line.edgeInsets) = (7, NSEdgeInsets(top: 0, left: 8, bottom: 0, right: 8))
        line.frame.size = NSSize(width: 60, height: 28)
        left.view = line
        stream.titleVisibility = .hidden // The heading has the picture beside it.
        stream.addTitlebarAccessoryViewController(left)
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
        fitHeading()
    }

    /// The name gets what everything else leaves, and is shortened. In the narrowest window only the picture stays, and
    /// "View only", which explains why nothing can be clicked.
    func fitHeading() {
        guard let line = heading.superview else { return }
        let side = watching.isHidden ? 0 : 7 + watching.intrinsicContentSize.width
        let picture: CGFloat = 42, most: CGFloat = names.count > 1 ? 420 : 260
        let buttons = stream.standardWindowButton(.zoomButton)?.frame.maxX ?? 70
        let room = stream.frame.width - buttons - (corner.isHidden ? 0 : corner.frame.width) - side - 12
        heading.setAccessibilityLabel(names.joined(separator: " › ")) // All of it, however little is shown.
        heading.stringValue = shortPath(names, min(room, most) - picture - 13, .titleBarFont(ofSize: 0))
        let need = min(picture + 7 + heading.intrinsicContentSize.width, most)
        heading.isHidden = room < min(need, picture + 47)
        portrait.setAccessibilityElement(heading.isHidden) // Then the picture says it.
        portrait.setAccessibilityLabel(heading.accessibilityLabel())
        line.frame.size.width = max(0, min(heading.isHidden ? picture : need, room) + side)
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

    @discardableResult
    func page(_ candidate: Candidate, _ title: String, _ detail: String, problem: String? = nil, digits: String? = nil, scope: String? = nil, warning: Bool = false,
              busy: Bool = false, cancel: Bool = true, _ name: String? = "Codes Match", _ action: Selector? = nil, key: Bool = false) -> NSButton {
        drawAgain = { [weak self] in
            self?.page(candidate, title, detail, problem: problem, digits: digits, scope: scope, warning: warning, busy: busy, cancel: cancel, name, action, key: key)
        }
        // It keeps the reason to itself. The question comes there as soon as it can.
        let detail = later ? "\(candidate.name) can’t ask right now. It asks as soon as nobody is connected there and its screen is unlocked." : detail
        settled.again() // The button in this place means something else now.
        sheet.makeFirstResponder(nil)
        sheet.defaultButtonCell = nil
        let back = NSButton(title: "Cancel", target: self, action: #selector(self.cancel))
        back.keyEquivalent = "\u{1b}"
        back.isEnabled = cancel
        let next = NSButton(title: name ?? "", target: self, action: action)
        next.cell?.representedObject = candidate
        let approves = action == #selector(approve(_:))
        (next.isEnabled, next.isHidden) = (action != nil && (!approves || proof != nil) && !(digits != nil && later), name == nil)
        if approves { next.toolTip = "With this Mac’s SSH access" }
        // Return confirms only a retry.
        if key { next.keyEquivalent = "\r" } else if next.isEnabled { next.bezelColor = .controlAccentColor }
        if digits != nil, compared { waits(next) }
        remaining.stringValue = timeLeft
        sheet.contentView = pairingPage(link(.laptop, candidate.phone ? .phone : .desktop), candidate.name, title, detail, problem: problem, digits: digits,
                                        remaining: digits == nil ? nil : remaining, scope: scope, warning: warning, busy: busy, back, next)
        return next
    }

    /// This side has confirmed.
    func waits(_ button: NSButton) {
        (button.title, button.isEnabled, button.bezelColor) = ("Waiting…", false, nil) // White on pale blue can't be read.
    }

    /// All of it stands there from the start. Only the button lights up later.
    func waitThere(_ candidate: Candidate, replacing: Bool, ssh: Bool) {
        let scope = replacing ? "This Mac will replace the paired device and gain control, audio and clipboard access."
                              : "This Mac can view and control the desktop, hear audio and sync clipboard text."
        page(candidate, "Pair with \(candidate.name)", "Click Allow on \(candidate.name).", scope: scope, warning: replacing,
             ssh ? "Approve from This Mac" : nil, #selector(approve(_:)))
    }

    func remoteFailure(_ candidate: Candidate, trust: Bool) {
        if trust { page(candidate, "Can’t verify \(candidate.name) over SSH", "You can still approve on the desktop.", nil) }
        else {
            page(candidate, "Remote approval unavailable", "Click Allow on the desktop or run lumen pair there.",
                 "Try Again", #selector(approve(_:)))
        }
    }

    /// A dimmed, greyed overlay with Disconnect, or a passing notice at the top of the stream.
    func banner(_ text: String, picture: NSImage? = nil, dim: Bool) -> NSView {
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
        if let picture { bar.addArrangedSubview(NSImageView(image: picture)) }
        let title = NSTextField(labelWithString: text)
        title.lineBreakMode = .byTruncatingTail
        title.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        title.font = .systemFont(ofSize: 14, weight: .medium)
        bar.addArrangedSubview(title)
        if dim { bar.addArrangedSubview(NSButton(title: "Disconnect", target: self, action: #selector(cancel))) }
        screen.addSubview(backdrop)
        backdrop.addSubview(bar)
        bar.translatesAutoresizingMaskIntoConstraints = false
        bar.centerXAnchor.constraint(equalTo: backdrop.centerXAnchor).isActive = true
        bar.widthAnchor.constraint(lessThanOrEqualTo: backdrop.widthAnchor, constant: -24).isActive = true
        if dim { bar.centerYAnchor.constraint(equalTo: backdrop.centerYAnchor).isActive = true }
        else { bar.topAnchor.constraint(equalTo: backdrop.topAnchor, constant: tab == nil ? 20 : 40).isActive = true }
        return backdrop
    }

    /// Its name at the top edge of a full screen, without a title bar.
    func nameplate(_ picture: NSImage) -> NSView {
        let face = NSImageView(image: picture), name = NSTextField(labelWithString: stream.title), plate = NSStackView(views: [face, name])
        face.imageScaling = .scaleProportionallyDown
        (name.font, name.lineBreakMode) = (.systemFont(ofSize: 13, weight: .semibold), .byTruncatingMiddle)
        plate.appearance = NSAppearance(named: .darkAqua)
        plate.wantsLayer = true
        plate.layer?.backgroundColor = NSColor(white: 0.12, alpha: 1).cgColor
        plate.layer?.cornerRadius = 9
        plate.layer?.maskedCorners = [.layerMinXMinYCorner, .layerMaxXMinYCorner]
        (plate.spacing, plate.edgeInsets) = (7, NSEdgeInsets(top: 3, left: 10, bottom: 4, right: 12))
        let sheet = Notice(frame: screen.bounds) // Clicks go through it.
        sheet.autoresizingMask = [.width, .height]
        screen.addSubview(sheet)
        sheet.addSubview(plate)
        plate.translatesAutoresizingMaskIntoConstraints = false
        NSLayoutConstraint.activate([face.widthAnchor.constraint(equalToConstant: 26), face.heightAnchor.constraint(equalToConstant: 20),
                                     name.widthAnchor.constraint(lessThanOrEqualToConstant: 240),
                                     plate.topAnchor.constraint(equalTo: sheet.topAnchor), plate.centerXAnchor.constraint(equalTo: sheet.centerXAnchor)])
        return sheet
    }
}
