import AppKit

/// What "Open apps" shows: the desktop's windows by where they are, or the programs it can start.
/// Titles are private. Only the open list holds them, and nothing here may log, save or pass them on.
struct AppList {
    struct Program: Equatable { let id: Int, name: String }
    struct Row: Equatable {
        let key: Int // A window's number, from 65536 a program to start. Negative for a heading.
        let program: Program?, title: String
        var below = "", beside = "", active = false, alert = false, waits = false, failed = false
        var place = 0, monitors = Set<Int>() // Where it is, and the monitors to show for that.
    }
    /// Places besides the monitors, which count from the left.
    static let here = -1, elsewhere = 256

    var starts = false // Programs, if the desktop offers it.
    private(set) var rows = [Row]()
    private(set) var chosen: Int? // The row for Return. The button below the rows comes after the last one.
    private(set) var starting = false, monitors = 0, query = ""
    private var locked = false, told = [Bool: [Row]]() // What the desktop sent: programs to start (true) and windows.
    private var asked: (key: Int, name: String)? // The last request. Typing on doesn't undo it.

    /// Windows (1) or programs to start (2), in the layout of protocol/src/apps.rs. The library has checked it.
    mutating func read(_ kind: Int, _ data: Data) {
        var rest = [UInt8](data)[...], all = [Row]()
        func byte() -> Int { Int(rest.removeFirst()) }
        func id() -> Int { byte() << 8 | byte() }
        func text() -> String {
            let count = byte()
            defer { rest.removeFirst(count) }
            return String(decoding: rest.prefix(count), as: UTF8.self)
        }
        let before = locked
        if kind == 2 {
            while !rest.isEmpty {
                let program = Program(id: id(), name: text())
                all.append(Row(key: 65536 + program.id, program: program, title: program.name))
            }
        } else {
            locked = byte() & 1 != 0
        }
        if kind == 1 && !locked {
            monitors = byte()
            let seen = byte(), programs = (0..<id()).map { _ in Program(id: id(), name: text()) }
            while !rest.isEmpty {
                let key = id(), owner = id(), monitor = byte(), flags = byte(), title = text()
                let program = programs.first { $0.id == owner }!
                let below = (title.isEmpty ? [] : [program.name]) + (flags & 1 != 0 ? ["Minimized"] : [])
                let place = flags & 2 != 0 ? Self.elsewhere : monitor == seen ? Self.here : monitor
                all.append(Row(key: key, program: program, title: title.isEmpty ? program.name : title,
                               below: below.joined(separator: " · "), active: flags & 4 != 0, alert: flags & 8 != 0,
                               place: place, monitors: [monitor]))
            }
        }
        told[kind == 2] = all
        refresh(moving: locked != before)
    }

    private func name(_ place: Int) -> String {
        place == Self.here ? "Here" : place == Self.elsewhere ? "Other desktop"
            : place == 0 ? "Left" : place == monitors - 1 ? "Right" : "Center"
    }

    private var words: [Substring] { query.split(separator: " ") }
    /// Where each typed word is, whatever its case, accents and width.
    func marks(_ text: String) -> [Range<String.Index>?] {
        words.map { text.range(of: $0, options: [.caseInsensitive, .diacriticInsensitive, .widthInsensitive]) }
    }

    /// Rows never move under the pointer. A change that would move them waits for the next letter or page.
    private mutating func refresh(moving: Bool = false) {
        var next = locked ? [] : (told[starting] ?? []).filter { !marks($0.title + " " + $0.program!.name).contains(nil) }
        if !starting && words.isEmpty {
            next = Dictionary(grouping: next, by: \.place).sorted { $0.key < $1.key }.flatMap { place, group in
                let title = name(place) + (0..<Self.elsewhere ~= place ? " monitor" : "")
                return [Row(key: -2 - place, program: nil, title: title, place: place, monitors: Set(group.flatMap(\.monitors)))] + group
            }
        } else if !starting {
            for i in next.indices { next[i].beside = name(next[i].place) }
        }
        if moving || rows.isEmpty {
            rows = next
            chosen = stops.first
            // Return alone brings the window that was used last somewhere else. If all are here, not the one in use.
            if !starting && words.isEmpty, let all = told[false],
               let best = all.first(where: { $0.place != Self.here }) ?? all.first(where: { !$0.active }) {
                chosen = rows.firstIndex { $0.key == best.key }
            }
        } else {
            rows = rows.map { old in old.waits || old.failed ? old : next.first { $0.key == old.key } ?? old }
        }
    }

    /// Whether the button leads to the programs or back.
    var turns: Bool { !locked && (starts || starting) }
    private var stops: [Int] {
        told[starting] == nil ? [] : rows.indices.filter { rows[$0].key >= 0 } + (turns ? [rows.count] : [])
    }
    /// What to say in place of rows, if anything.
    var nothing: String? {
        locked ? "The desktop is locked" : !rows.isEmpty || told[starting] == nil ? nil : words.isEmpty ? "No open apps" : "No matches"
    }

    mutating func search(_ text: String) {
        query = text
        refresh(moving: true)
    }

    /// What was typed stays if nothing here has that name.
    mutating func turn() {
        if !rows.isEmpty { query = "" }
        starting.toggle()
        refresh(moving: true)
    }

    mutating func move(_ step: Int) {
        guard let chosen, let at = stops.firstIndex(of: chosen) else { return }
        self.chosen = stops[(at + step + stops.count) % stops.count]
    }

    mutating func choose(_ row: Int) { if stops.contains(row) { chosen = row } }

    /// What to ask the desktop for. The same row waits for its answer first.
    mutating func pick() -> (request: Int, id: Int)? {
        guard let chosen, chosen < rows.count, !rows[chosen].waits || asked?.key != rows[chosen].key else { return nil }
        let key = rows[chosen].key
        if starting || rows[chosen].failed { rows[chosen].beside = starting ? "Starting…" : "" }
        (rows[chosen].waits, rows[chosen].failed, asked) = (true, false, (key, rows[chosen].program!.name))
        return (1 + key >> 16, key & 65535)
    }

    /// Whether the list has done its work, and what to say about it.
    mutating func answer(_ request: Int, _ id: Int, _ code: Int) -> (done: Bool, text: String?) {
        guard let asked, asked.key == (request - 1) << 16 + id else { return (false, nil) }
        if code < 2 { return (true, code == 1 ? nil : asked.name + (request == 1 ? " moved here" : " started")) }
        let text = request == 2 ? "Couldn’t start" : code == 2 ? "Already closed" : "Couldn’t move"
        if let row = rows.firstIndex(where: { $0.key == asked.key }) {
            (rows[row].beside, rows[row].waits, rows[row].failed) = (text, false, true)
        }
        return (false, text)
    }
}

/// The search field keeps the keyboard, but the chosen row looks like the one it belongs to.
private final class AppRow: NSTableRowView {
    override var isEmphasized: Bool { get { true } set {} }
}

/// A held key or a double click is one step. Otherwise it would undo that step or go on to the next page.
private var repeats: Bool {
    guard let event = NSApp.currentEvent else { return false }
    return event.type == .keyDown ? event.isARepeat : [.leftMouseDown, .leftMouseUp].contains(event.type) && event.clickCount > 1
}

private func announce(_ text: String) {
    NSAccessibility.post(element: NSApp!, notification: .announcementRequested,
                         userInfo: [.announcement: text, .priority: NSAccessibilityPriorityLevel.medium.rawValue])
}

/// The open list. Everything it knows goes with it when it closes.
final class AppsPage: NSViewController, NSSearchFieldDelegate, NSTableViewDataSource, NSTableViewDelegate {
    weak var apps: Apps?
    var list = AppList()
    let field = NSSearchField(), table = NSTableView()
    private let all = NSStackView(), scroll = NSScrollView()
    private let nothing = NSTextField(labelWithString: ""), verb = NSTextField(labelWithString: "")
    private lazy var button = NSButton(title: " ", image: NSImage(), target: self, action: #selector(turn))
    private lazy var height = scroll.heightAnchor.constraint(equalToConstant: apps?.height ?? 0)

    override func loadView() {
        (field.delegate, field.controlSize) = (self, .large)
        table.addTableColumn(NSTableColumn())
        (table.dataSource, table.delegate, table.target, table.action) = (self, self, self, #selector(click))
        (table.headerView, table.style, table.backgroundColor, table.intercellSpacing) = (nil, .inset, .clear, .zero)
        (table.refusesFirstResponder, button.refusesFirstResponder) = (true, true) // Typing goes on after a click.
        (scroll.documentView, scroll.drawsBackground, scroll.hasVerticalScroller, scroll.autohidesScrollers) = (table, false, true, true)
        (button.font, button.contentTintColor) = (.systemFont(ofSize: 13, weight: .medium), .linkColor)
        (button.bezelStyle, button.bezelColor, button.tintProminence) = (.accessoryBarAction, .controlAccentColor, .primary)
        (nothing.textColor, verb.textColor, verb.font) = (.secondaryLabelColor, .secondaryLabelColor, .systemFont(ofSize: 12))
        let line = NSBox(), foot = NSStackView(views: [button])
        line.boxType = .separator
        foot.setViews([cap("↑"), cap("↓"), cap("↵"), verb, cap("esc")], in: .trailing)
        foot.spacing = 5
        all.setViews([field, scroll, line, foot], in: .top)
        (all.orientation, all.spacing, all.edgeInsets) = (.vertical, 0, NSEdgeInsets(top: 12, left: 12, bottom: 10, right: 12))
        all.setCustomSpacing(3, after: field)
        all.setCustomSpacing(6, after: line)
        for part in all.views { part.widthAnchor.constraint(equalToConstant: part === scroll ? 340 : 316).isActive = true }
        view = NSView()
        for part in [all, nothing] {
            view.addSubview(part)
            part.translatesAutoresizingMaskIntoConstraints = false // The popover follows their size.
        }
        NSLayoutConstraint.activate([
            height, foot.heightAnchor.constraint(equalToConstant: 20),
            all.topAnchor.constraint(equalTo: view.topAnchor), all.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            nothing.centerXAnchor.constraint(equalTo: scroll.centerXAnchor), nothing.centerYAnchor.constraint(equalTo: scroll.centerYAnchor)])
        show()
    }

    /// Every step of the user and all news from the desktop go through here. New rows show the chosen one, and so do keys.
    @discardableResult
    func change<T>(follow: Bool = false, _ step: (inout AppList) -> T) -> T {
        let old = list, result = step(&list), rows = list.rows
        let new = old.query != list.query || old.rows.map(\.key) != rows.map(\.key)
        if new { table.reloadData() } else { redraw { old.rows[$0] != rows[$0] || [old.chosen, list.chosen].contains($0) } }
        show()
        if follow || new, let row = list.chosen {
            view.layoutSubtreeIfNeeded() // The list may have another height now.
            for i in [row - 1, row] { table.scrollRowToVisible(i) } // With its heading, or one more on the way up.
            var texts = [nothing.stringValue, button.title]
            if row < rows.count { texts = [rows[row].title, rows[row].below, rows[row].beside, rows[row].alert ? "Wants attention" : ""] }
            announce(texts.filter { !$0.isEmpty }.joined(separator: ", "))
        }
        return result
    }

    func redraw(where changed: (Int) -> Bool) {
        table.reloadData(forRowIndexes: IndexSet(list.rows.indices.filter(changed)), columnIndexes: [0])
    }

    private func show() {
        let count = list.rows.count, onButton = list.chosen == count
        table.selectRowIndexes(list.chosen == nil || onButton ? [] : [list.chosen!], byExtendingSelection: false)
        button.title = list.starting ? "Open Apps" : "Start an App"
        button.image = NSImage(systemSymbolName: list.starting ? "chevron.left" : "plus", accessibilityDescription: button.title)
        (button.isBordered, button.isHidden) = (onButton, !list.turns)
        verb.stringValue = onButton ? "Open" : list.starting ? "Start" : "Bring here"
        (nothing.stringValue, nothing.isHidden) = (list.nothing ?? "", list.nothing == nil)
        if list.nothing != nil { height.constant = 72 } else if count > 0 { height.constant = min(560, table.intrinsicContentSize.height) }
        if !list.starting && list.query.isEmpty { apps?.height = height.constant }
        preferredContentSize = all.fittingSize
    }

    /// Comes with every letter, before a Return behind it. The field's action would come later.
    func controlTextDidChange(_ notification: Notification) {
        let text = field.stringValue
        change { $0.search(text) }
    }

    func control(_ control: NSControl, textView: NSTextView, doCommandBy key: Selector) -> Bool {
        switch key {
        case #selector(moveUp): change(follow: true) { $0.move(-1) }
        case #selector(moveDown): change(follow: true) { $0.move(1) }
        case #selector(insertNewline): pick()
        case #selector(cancelOperation): apps?.close()
        default: return false
        }
        return true
    }

    func pick(byMouse: Bool = false) {
        // The answer can be faster than the next click of a double or triple click, which would then land on the picture.
        if byMouse { apps?.screen.input?.noClicksUntil = CACurrentMediaTime() + NSEvent.doubleClickInterval }
        if repeats { return }
        if list.chosen == list.rows.count { return turn() }
        if let (request, id) = change({ $0.pick() }) { apps?.send(request, id) }
    }

    @objc func turn() {
        if repeats { return }
        change(follow: true) { $0.turn() }
        if field.stringValue != list.query { field.stringValue = list.query }
        if list.starting { apps?.send(4, 0) }
    }

    @objc private func click() { if list.chosen == table.clickedRow { pick(byMouse: true) } }

    /// ⌃⌘F is meant for the window with the picture. A popover can't do it.
    @objc func toggleFullScreen(_ sender: Any?) {
        let window = apps?.screen.window
        apps?.close()
        window?.toggleFullScreen(sender)
    }

    func tableViewSelectionDidChange(_ notification: Notification) {
        let row = table.selectedRow
        if row >= 0, row != list.chosen { change { $0.choose(row) } }
    }

    func numberOfRows(in table: NSTableView) -> Int { list.rows.count }
    func tableView(_ table: NSTableView, rowViewForRow row: Int) -> NSTableRowView? { AppRow() }
    func tableView(_ table: NSTableView, shouldSelectRow row: Int) -> Bool { list.rows[row].key >= 0 }
    func tableView(_ table: NSTableView, heightOfRow row: Int) -> CGFloat { list.rows[row].key < 0 ? 28 : list.starting ? 36 : 44 }

    func tableView(_ table: NSTableView, viewFor column: NSTableColumn?, row index: Int) -> NSView? {
        let row = list.rows[index], icon = NSImageView(), cut = NSMutableParagraphStyle()
        cut.lineBreakMode = .byTruncatingTail
        func text(_ string: String, _ size: CGFloat, _ weight: NSFont.Weight, _ color: NSColor) -> NSMutableAttributedString {
            let font = NSFont.systemFont(ofSize: size, weight: weight)
            return .init(string: string, attributes: [.font: font, .foregroundColor: color, .paragraphStyle: cut])
        }
        icon.cell?.setAccessibilityElement(row.alert)
        icon.cell?.setAccessibilityLabel("Wants attention")
        guard let program = row.program else {
            icon.image = sign(row.monitors, seen: row.place == AppList.here)
            return NSStackView(views: [icon, NSTextField(labelWithAttributedString: text(row.title, 11, .semibold, .secondaryLabelColor))])
        }
        (icon.image, icon.imageScaling) = (apps?.icon(program), .scaleProportionallyUpOrDown)
        for side in [icon.widthAnchor, icon.heightAnchor] { side.constraint(equalToConstant: 28).isActive = true }
        if row.alert {
            let dot = NSImageView(frame: NSRect(x: 20, y: 20, width: 10, height: 10))
            dot.image = NSImage(systemSymbolName: "circle.fill", accessibilityDescription: nil)!
                .withSymbolConfiguration(.init(paletteColors: [.systemOrange]))
            icon.addSubview(dot)
        }
        var title = row.title
        if title.count > 32, let mark = list.marks(title).compactMap(\.self).first {
            // A long title loses its end, and the match with it. So begin shortly before that.
            let before = title[..<mark.lowerBound].count
            if before > 20 { title = "…" + title.dropFirst(before - 12) }
        }
        let lines = text(title, 13, .semibold, .labelColor)
        // The chosen row is blue itself. AppKit turns all other colours white there.
        for case let mark? in list.marks(title) where index != list.chosen {
            lines.addAttribute(.foregroundColor, value: NSColor.linkColor, range: NSRange(mark, in: title))
        }
        if !row.below.isEmpty { lines.append(text("\n" + row.below, 12, .regular, .secondaryLabelColor)) }
        let label = NSTextField(labelWithAttributedString: lines), line = NSStackView(views: [icon, label])
        (label.maximumNumberOfLines, label.allowsExpansionToolTips) = (2, true)
        label.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        if !row.beside.isEmpty {
            let color: NSColor = row.failed && index != list.chosen ? .systemRed : .secondaryLabelColor
            line.setViews([NSTextField(labelWithAttributedString: text(row.beside, 12, .regular, color))], in: .trailing)
        }
        line.spacing = 10
        return line
    }

    /// The monitors from left to right. The one that is shown is filled, and where these windows are is strong.
    private func sign(_ lit: Set<Int>, seen: Bool) -> NSImage {
        NSImage(size: NSSize(width: 11 * list.monitors - 1, height: 12), flipped: true) { [count = list.monitors] _ in
            for i in 0..<count {
                let left = CGFloat(i) * 11, frame = NSRect(x: left + 0.5, y: 1.5, width: 9, height: 7)
                let path = NSBezierPath(roundedRect: frame, xRadius: 1.5, yRadius: 1.5)
                let color = NSColor.there, strong = lit.contains(i)
                if strong {
                    color.withAlphaComponent(seen ? 1 : 0.2).set()
                    path.fill()
                    path.lineWidth = 1.4
                }
                color.withAlphaComponent(strong ? 1 : 0.45).set()
                path.stroke()
                guard strong else { continue }
                NSRect(x: left + 2, y: 10, width: 6, height: 1).fill()
            }
            return true
        }
    }

    /// A key as it looks on the keyboard.
    private func cap(_ text: String) -> NSView {
        let name = NSAttributedString(string: text, attributes: [.font: NSFont.systemFont(ofSize: 11, weight: .medium),
                                                                 .foregroundColor: NSColor.secondaryLabelColor])
        let size = name.size(), view = NSImageView()
        view.image = NSImage(size: NSSize(width: max(18, size.width + 8), height: 18), flipped: false) { rect in
            NSColor.quaternaryLabelColor.setFill()
            NSBezierPath(roundedRect: rect, xRadius: 4, yRadius: 4).fill()
            name.draw(at: NSPoint(x: rect.midX - size.width / 2, y: rect.midY - size.height / 2))
            return true
        }
        view.cell?.setAccessibilityElement(false)
        return view
    }
}

/// "Open apps" for one session: the list in a popover below its button.
final class Apps: NSObject, NSPopoverDelegate {
    let screen: Screen, send: (Int, Int) -> Void
    private let offer: Int, button: NSButton, popover: NSPopover, say: (String) -> Void
    private var icons = [Int: NSImage](), coming = [Int: AppList.Program]() // By program.
    private var clicks: Any?
    private(set) var page: AppsPage? { didSet { button.tintProminence = page == nil ? .none : .secondary } }
    var height: CGFloat = 300 // The list opens before the desktop answers, as high as last time.

    init(_ offer: Int, button: NSButton, screen: Screen, popover: NSPopover = NSPopover(),
         send: @escaping (Int, Int) -> Void, say: @escaping (String) -> Void) {
        (self.offer, self.button, self.screen, self.popover, self.send, self.say) = (offer, button, screen, popover, send, say)
        super.init()
        (popover.delegate, popover.animates) = (self, false)
    }

    func toggle() {
        if repeats { return }
        if page != nil { return close() }
        guard let input = screen.input, screen.window?.attachedSheet == nil else { return }
        let page = AppsPage()
        (page.apps, page.list.starts, self.page) = (self, offer & 2 != 0, page)
        screen.interact { input.paused = true }
        popover.contentViewController = page
        // Below the button at the end of the title bar. A full screen hides the bar, and the list hangs from the same place.
        let place = NSRect(x: screen.bounds.maxX - 10 - button.frame.width / 2, y: screen.bounds.maxY - 1, width: 1, height: 1)
        popover.show(relativeTo: place, of: screen, preferredEdge: .minY)
        if !popover.isShown { return close() } // The window is in the Dock, for example.
        let own = page.view.window
        // With another app in front the titles must be gone. AppKit doesn't say that a popover has lost the keyboard.
        NotificationCenter.default.addObserver(self, selector: #selector(close), name: NSApplication.didResignActiveNotification, object: nil)
        // A click on the picture or the button only closes the list, unless it's the second one on the button.
        clicks = NSEvent.addLocalMonitorForEvents(matching: [.leftMouseDown, .rightMouseDown, .otherMouseDown]) { [weak self] event in
            guard let self, event.window !== own else { return event }
            let hit = [screen, button].first {
                $0.window === event.window && $0.bounds.contains($0.convert(event.locationInWindow, from: nil))
            }
            if hit !== button || event.clickCount < 2 { close() }
            return hit == nil ? event : nil
        }
        send(5, 0)
    }

    @objc func close() {
        if page == nil { return }
        page = nil
        NotificationCenter.default.removeObserver(self)
        if let clicks { NSEvent.removeMonitor(clicks) }
        clicks = nil // Removing it twice would crash.
        popover.close()
        popover.contentViewController = nil
        icons.removeAll()
        coming.removeAll()
        screen.input?.paused = false
        screen.input?.syncCaps(ifChanged: true) // Caps Lock was kept here too.
        send(0, 0)
    }

    func popoverDidClose(_ notification: Notification) { if !popover.isShown { close() } }

    func receive(_ kind: Int, _ data: Data) {
        guard let page else { return }
        let bytes = [UInt8](data)
        switch kind {
        case 0:
            close()
            say("Open Apps isn’t available right now")
        case 1, 2: page.change { $0.read(kind, data) }
        case 3:
            let id = Int(bytes[0]) << 8 | Int(bytes[1])
            guard let program = coming.removeValue(forKey: id) else { return } // Only icons that were asked for.
            if icons.count == 700 { icons.removeAll() } // More than a desktop shows at once.
            icons[id] = NSImage(data: Data(bytes[2...])) ?? letter(program)
            page.redraw { page.list.rows[$0].program?.id == id }
        case 4:
            let (done, text) = page.change { $0.answer(Int(bytes[0]), Int(bytes[1]) << 8 | Int(bytes[2]), Int(bytes[3])) }
            if done { close() }
            if let text { done ? say(text) : announce(text) }
        default: break
        }
    }

    /// Asks for it when a row with it comes on screen.
    func icon(_ program: AppList.Program) -> NSImage? {
        if offer & 4 == 0 { return letter(program) }
        if icons[program.id] == nil, coming.updateValue(program, forKey: program.id) == nil { send(3, program.id) }
        return icons[program.id]
    }

    private func letter(_ program: AppList.Program) -> NSImage? {
        NSImage(systemSymbolName: program.name.prefix(1).lowercased() + ".square.fill", accessibilityDescription: nil)
            ?? NSImage(systemSymbolName: "app.fill", accessibilityDescription: nil)
    }
}
