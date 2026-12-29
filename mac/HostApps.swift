import AppKit
import ApplicationServices
import Synchronization

/// "Open apps" for a viewer of this Mac: what is open, what can be started, and one of them to the front.
/// Titles go to that viewer only. Nothing here may log or save them.
final class HostApps: @unchecked Sendable {
    /// The layout of protocol/src/apps.rs. The library cleans the names and titles.
    struct List: Equatable {
        struct Row: Equatable { let id: UInt16, program: Int, monitor: Int, flags: UInt8, title: String }
        static let minimized: UInt8 = 1, elsewhere: UInt8 = 2, active: UInt8 = 4, most = 200
        var monitors = 1, seen = 0, names = [Int: String](), rows = [Row]()

        var data: Data {
            let rows = rows.prefix(Self.most), programs = Set(rows.map(\.program)).sorted()
            var out = Data([0, UInt8(clamping: monitors), UInt8(clamping: seen)])
            out.number(programs.count)
            for program in programs { out.name(program, names[program] ?? "") }
            for row in rows {
                out.number(Int(row.id))
                out.number(row.program)
                out.append(contentsOf: [UInt8(clamping: row.monitor), row.flags])
                out.text(row.title)
            }
            return out
        }
    }
    /// A window as macOS lists it, those in view first and front to back. The others can be on another Space, minimized, a tab
    /// or closed long ago. Hidden: its program keeps it out of screen sharing.
    struct Place { let pid: pid_t, name: String, frame: CGRect, hidden: Bool, visible: Bool }
    /// Which of those a window of a program is. Unsure: it can be a hidden one, so it stays out.
    enum Match: Hashable { case place(Int), none, unsure }
    typealias Open = (URL, @escaping (pid_t?) -> Void) -> Void

    private struct Program { let url: URL, name: String; var starts = false }
    /// An entry is one in the program's own Window menu, the only one that knows its windows on all Spaces. Without either, it's
    /// a program that has no window to show.
    private struct Window {
        var id: UInt16 = 0; let pid: pid_t, element: AXUIElement?, entry: AXUIElement?, title: String
        var whole: Bool { element == nil && entry == nil }
    }
    /// Known: it is one that AppKit keeps, so without entries the program has no open window.
    private struct Menu { let read: Date, known: Bool, entries: [(title: String, element: AXUIElement)] }
    private struct Moved { let element: AXUIElement, frame: CGRect, minimized: Bool }
    private struct State { var title = "", ordinary = false, minimized = false, full = false, frame = CGRect.null }

    private let display: CGDirectDisplayID, screens: () -> [(CGDirectDisplayID, CGRect)], open: Open, permitted: () -> Bool
    // Programs answer Accessibility in their own time, so neither the main thread nor the pictures may wait for it.
    private let queue = DispatchQueue(label: "org.lumen.apps", qos: .userInitiated)
    private let drawing = DispatchQueue(label: "org.lumen.apps.icons", qos: .utility)
    private var programs = [Program](), windows = [Window](), count: UInt16 = 0
    private var moved = [Moved](), silent = [pid_t: Date](), menus = [pid_t: Menu]()
    /// How many have ended. Counted at once, whatever the queue is doing.
    let sessions = Atomic(0)
    // For the request in hand: whether it still counts, how long it may take, and the programs that didn't answer it.
    private var may: () -> Bool = { false }, until = 0.0, mute = Set<pid_t>()

    init(_ display: CGDirectDisplayID, screens: @escaping () -> [(CGDirectDisplayID, CGRect)] = HostApps.monitors,
         open: @escaping Open = HostApps.launch, permitted: @escaping () -> Bool) {
        (self.display, self.screens, self.open, self.permitted) = (display, screens, open, permitted)
        AXUIElementSetMessagingTimeout(AXUIElementCreateSystemWide(), 0.3) // For all calls of this process.
    }

    /// Kind 0 the windows, 1 to 4 the viewer's requests in protocol/src/apps.rs. 253 is the end of a session, 254 of a list, and 255
    /// of the whole visit, once a lost viewer hasn't come back.
    /// `wanted` says whether that viewer is still there and has the list open. It's asked again right before anything happens.
    func ask(_ kind: UInt32, _ id: UInt16, wanted: @escaping () -> Bool = { true }, answer: @escaping (Data) -> Void = { _ in }) {
        if kind == 253 || kind == 255 { sessions.add(1, ordering: .relaxed) }
        if kind == 253 { return }
        queue.async { [self] in
            if kind == 254 { return forget() }
            if kind == 255 { return leave() }
            let may = { [permitted] in wanted() && permitted() }
            begin(may)
            let no = Data([kind == 0 ? 1 : Self.failed]) // Locked, or it failed.
            guard may() else { return answer(no) }
            switch kind {
            case 0:
                let list = list().data
                answer(may() ? list : no)
            case 1: answer(Data([bring(id)]))
            case 2: start(Int(id), answer)
            case 3:
                let url = programs.indices.contains(Int(id)) ? programs[Int(id)].url : nil
                drawing.async {
                    let icon = may() ? url.flatMap(Self.icon) : nil
                    answer(may() ? icon ?? Data() : Data())
                }
            default:
                let programs = startable()
                answer(may() ? programs : Data())
            }
        }
    }

    /// Nothing may hold up the way back of the windows for long, whatever a program does.
    private func begin(_ may: @escaping () -> Bool, for seconds: Double = 2) {
        (self.may, until, mute) = (may, Self.now + seconds, [])
    }
    private static var now: Double { ProcessInfo.processInfo.systemUptime }

    /// Whether nothing has ended since that one, for what goes on after its answer.
    func lasts(_ session: Int) -> () -> Bool {
        { [weak self] in self.map { session == $0.sessions.load(ordering: .relaxed) && $0.permitted() } == true }
    }

    /// Waits until all windows are back, at most five seconds.
    func finish() {
        let done = DispatchSemaphore(value: 0)
        queue.async { done.signal() }
        _ = done.wait(timeout: .now() + 5)
    }

    // MARK: The list

    func list() -> List {
        let screens = self.screens(), order = Self.places(), front = NSWorkspace.shared.frontmostApplication?.processIdentifier
        var list = List(monitors: screens.count, seen: screens.firstIndex { $0.0 == display } ?? 255)
        var rows = [(rank: Int, program: Int, monitor: Int, flags: UInt8)](), found = [Window]()
        for app in NSWorkspace.shared.runningApplications where app.activationPolicy == .regular && !app.isTerminated {
            let pid = app.processIdentifier
            guard pid != getpid(), let url = app.bundleURL ?? app.executableURL else { continue }
            let program = place(url, app.localizedName), ranks = order.indices.filter { order[$0].pid == pid }, own = ranks.map { order[$0] }
            list.names[program] = programs[program].name
            func add(_ element: AXUIElement?, _ entry: AXUIElement?, _ rank: Int, _ frame: CGRect?, _ flags: UInt8, _ title: String) {
                found.append(Window(pid: pid, element: element, entry: entry, title: title))
                rows.append((rank, program, frame.flatMap { Self.monitor($0, screens.map(\.1)) } ?? list.seen, flags))
            }
            let known = elements(pid).compactMap { one in state(one).map { (one, $0) } }
            let main = known.isEmpty ? nil : element(AXUIElementCreateApplication(pid), kAXFocusedWindowAttribute)
            let matches = Self.pair(known.map { ($0.1.frame, $0.1.title) }, own), used = Set(matches)
            var frames = [CGRect]()
            for ((element, state), match) in zip(known, matches) {
                guard state.ordinary, match != .unsure else { continue }
                var there = false, rank = Int.max
                if case .place(let at) = match { (there, rank) = (own[at].visible, ranks[at]) }
                if there { frames.append(state.frame) }
                let flags = state.minimized || app.isHidden ? List.minimized : there ? 0 : List.elsewhere
                add(element, nil, rank, state.frame, flags | (pid == front && main == element ? List.active : 0), state.title)
            }
            // macOS leaves out the windows on other Spaces, so with a program in full screen all those on the desktop.
            let left = own.indices.filter { !used.contains(.place($0)) }.map { own[$0] }.filter {
                !$0.visible && !$0.hidden && !$0.name.isEmpty && $0.frame.width >= 100 && $0.frame.height >= 50
            }
            let menu = left.isEmpty || silent[pid] != nil ? nil : menu(pid)
            if let menu {
                for (title, entry) in Self.others(menu.entries, besides: known.map(\.1.title), own).prefix(left.count) {
                    let frame = left.first { $0.name.hasPrefix(title) }?.frame, tab = frame.map(frames.contains) == true
                    add(nil, entry, .max, frame, app.isHidden ? List.minimized : tab ? 0 : List.elsewhere, title)
                }
            }
            let visible = own.contains(where: \.visible)
            if !found.contains(where: { $0.pid == pid }) && (!visible || silent[pid] != nil) {
                add(nil, nil, .max, nil, !visible && (silent[pid] != nil || menu?.known == false) ? List.elsewhere : 0, "")
            }
        }
        number(&found)
        windows = found
        list.rows = rows.enumerated().sorted { ($0.element.rank, $0.offset) < ($1.element.rank, $1.offset) }.map { i, row in
            .init(id: found[i].id, program: row.program, monitor: row.monitor, flags: row.flags, title: found[i].title)
        }
        return list
    }

    /// The same number for the same window as long as it's in the list, also when it changes between here and the menu. Never
    /// one that could be another window's.
    private func number(_ found: inout [Window]) {
        var old = windows
        func take(_ i: Int, _ at: Int) { found[i].id = old.remove(at: at).id }
        for i in found.indices {
            let new = found[i]
            if let at = old.firstIndex(where: {
                $0.pid == new.pid && (new.element != nil && $0.element == new.element
                    || new.entry != nil && $0.entry == new.entry && $0.title == new.title)
            }) { take(i, at) }
        }
        for i in found.indices where found[i].id == 0 {
            let new = found[i], same = old.indices.filter { old[$0].pid == new.pid && old[$0].title == new.title }
            if same.count == 1, old[same[0]].element == nil || new.element == nil, old[same[0]].whole == new.whole,
               found.filter({ $0.id == 0 && $0.pid == new.pid && $0.title == new.title }).count == 1 { take(i, same[0]) }
        }
        for i in found.indices where found[i].id == 0 {
            repeat { count &+= 1 } while count == 0 || (windows + found).contains { $0.id == count }
            found[i].id = count
        }
    }

    /// Entries of the Window menu for windows that aren't listed yet. A window can add the program's name to its title. If the
    /// program hides a window from screen sharing, only entries that are exactly another one's title count.
    static func others<T>(_ entries: [(title: String, element: T)], besides titles: [String], _ own: [Place]) -> [(title: String, element: T)] {
        var listed = titles, left = entries.filter { !$0.title.isEmpty }
        for same in [{ $0 == $1 }, { $0.hasPrefix($1) }] as [(String, String) -> Bool] {
            left.removeAll { entry in
                guard let at = listed.firstIndex(where: { same($0, entry.title) }) else { return false }
                listed.remove(at: at)
                return true
            }
        }
        let hidden = own.filter(\.hidden).map(\.name), shown = own.filter { !$0.hidden }.map(\.name)
        return hidden.isEmpty ? left : left.filter { entry in shown.contains(entry.title) && !hidden.contains { $0.hasPrefix(entry.title) } }
    }

    /// Titles and places change between the two questions to macOS. So first those that agree in both, then the rest by its frame,
    /// but never in a program that hides a window. There, one with a new title is missing until the next list.
    static func pair(_ windows: [(frame: CGRect, title: String)], _ own: [Place]) -> [Match] {
        var matches = [Match](repeating: .none, count: windows.count), free = Set(own.indices)
        func fits(_ i: Int, _ at: Int) -> Bool {
            let (a, b) = (windows[i].frame, own[at].frame)
            return abs(a.minX - b.minX) < 2 && abs(a.minY - b.minY) < 2 && abs(a.width - b.width) < 2 && abs(a.height - b.height) < 2
        }
        for i in windows.indices {
            let same = free.sorted().filter { own[$0].name == windows[i].title && fits(i, $0) }
            guard let first = same.first, !same.contains(where: { own[$0].hidden }) else { continue }
            matches[i] = .place(first)
            free.remove(first)
        }
        let secret = own.contains(where: \.hidden)
        for i in windows.indices where matches[i] == .none {
            let first = secret ? nil : free.sorted().first { fits(i, $0) }
            matches[i] = secret ? .unsure : first.map { .place($0) } ?? .none
            if let first { free.remove(first) }
        }
        return matches
    }

    /// Where most of it is.
    static func monitor(_ frame: CGRect, _ screens: [CGRect]) -> Int? {
        let shares = screens.map { screen -> Double in let part = screen.intersection(frame); return part.isNull ? 0 : part.width * part.height }
        return shares.max().flatMap { $0 > 0 ? shares.firstIndex(of: $0) : nil }
    }

    /// Counted from the left.
    static func monitors() -> [(CGDirectDisplayID, CGRect)] {
        var ids = [CGDirectDisplayID](repeating: 0, count: 16), count: UInt32 = 0
        CGGetActiveDisplayList(16, &ids, &count)
        return ids.prefix(Int(count)).map { ($0, CGDisplayBounds($0)) }.sorted { ($0.1.minX, $0.1.minY) < ($1.1.minX, $1.1.minY) }
    }

    private static func places() -> [Place] {
        func read(_ options: CGWindowListOption) -> [(Int, Place)] {
            (CGWindowListCopyWindowInfo([options, .excludeDesktopElements], kCGNullWindowID) as? [[String: Any]] ?? []).compactMap {
                guard $0[kCGWindowLayer as String] as? Int == 0, let pid = $0[kCGWindowOwnerPID as String] as? pid_t,
                      let number = $0[kCGWindowNumber as String] as? Int, let bounds = $0[kCGWindowBounds as String] as? NSDictionary,
                      let frame = CGRect(dictionaryRepresentation: bounds as CFDictionary) else { return nil }
                let hidden = $0[kCGWindowSharingState as String] as? UInt32 == CGWindowSharingType.none.rawValue
                return (number, Place(pid: pid, name: $0[kCGWindowName as String] as? String ?? "", frame: frame, hidden: hidden,
                                      visible: options == .optionOnScreenOnly))
            }
        }
        let front = read(.optionOnScreenOnly), seen = Set(front.map(\.0))
        return front.map(\.1) + read(.optionAll).filter { !seen.contains($0.0) }.map(\.1)
    }

    // MARK: One window

    /// The only way to another program. One that didn't answer a question isn't asked again for this request. A change can take
    /// longer than its answer may, as out of the Dock, and still happen.
    private func call(_ element: AXUIElement, changes: Bool = false, _ question: () -> AXError) -> Bool {
        var pid: pid_t = 0
        AXUIElementGetPid(element, &pid)
        guard Self.now < until, !mute.contains(pid) else { return false }
        let result = question()
        if result == .cannotComplete && !changes { mute.insert(pid) }
        return result == .success
    }

    /// The same for what changes something there. Meanwhile somebody may have disconnected or locked this Mac.
    private func act(_ element: AXUIElement, _ change: () -> AXError) -> Bool { may() && call(element, changes: true, change) }
    private func set(_ element: AXUIElement, _ name: String, _ value: CFTypeRef) {
        _ = act(element) { AXUIElementSetAttributeValue(element, name as CFString, value) }
    }
    /// The program does nothing else while its window goes into the Dock or comes out, for half a second.
    private func minimize(_ element: AXUIElement, _ on: Bool) {
        AXUIElementSetMessagingTimeout(element, 1)
        set(element, kAXMinimizedAttribute, on ? kCFBooleanTrue : kCFBooleanFalse)
        AXUIElementSetMessagingTimeout(element, 0) // As for all others again.
    }

    private func value(_ element: AXUIElement, _ name: String) -> CFTypeRef? {
        var value: CFTypeRef?
        return call(element) { AXUIElementCopyAttributeValue(element, name as CFString, &value) } ? value : nil
    }

    private func element(_ from: AXUIElement, _ name: String) -> AXUIElement? {
        guard let value = value(from, name), CFGetTypeID(value) == AXUIElementGetTypeID() else { return nil }
        return (value as! AXUIElement)
    }

    /// On another Space macOS leaves windows out here, but often still names the main one.
    private func elements(_ pid: pid_t) -> [AXUIElement] {
        if let since = silent[pid], Date().timeIntervalSince(since) < 5 { return [] }
        silent[pid] = nil
        let app = AXUIElementCreateApplication(pid)
        var all = value(app, kAXWindowsAttribute) as? [AXUIElement] ?? []
        if mute.contains(pid) { silent[pid] = Date() }
        for name in [kAXMainWindowAttribute, kAXFocusedWindowAttribute] {
            if let one = element(app, name), !all.contains(one) { all.append(one) }
        }
        return all
    }

    /// The program's windows in its Window menu. AppKit gives them this identifier in every language. The menu is one of the last.
    private func menu(_ pid: pid_t) -> Menu {
        if let menu = menus[pid], Date().timeIntervalSince(menu.read) < 2 { return menu }
        func inside(_ element: AXUIElement) -> [AXUIElement] { value(element, kAXChildrenAttribute) as? [AXUIElement] ?? [] }
        var entries = [(title: String, element: AXUIElement)](), known = false
        for menu in (element(AXUIElementCreateApplication(pid), kAXMenuBarAttribute).map(inside) ?? []).suffix(3).flatMap(inside) {
            for entry in inside(menu) {
                let kind = value(entry, kAXIdentifierAttribute) as? String
                if kind == "makeKeyAndOrderFront:" { entries.append((value(entry, kAXTitleAttribute) as? String ?? "", entry)) }
                known = known || kind == "makeKeyAndOrderFront:" || kind == "performMiniaturize:"
            }
        }
        let menu = Menu(read: Date(), known: known, entries: entries)
        menus[pid] = menu
        return menu
    }

    private static let attributes = [kAXTitleAttribute, kAXSubroleAttribute, kAXMinimizedAttribute, "AXFullScreen", kAXPositionAttribute,
                                     kAXSizeAttribute, kAXModalAttribute]

    /// `nil` if it's gone or doesn't answer.
    private func state(_ element: AXUIElement) -> State? {
        var values: CFArray?
        guard call(element, { AXUIElementCopyMultipleAttributeValues(element, Self.attributes as CFArray, [], &values) }),
              let found = values as? [AnyObject], found.count == Self.attributes.count else { return nil }
        var state = State(), at = CGPoint.zero, size = CGSize.zero
        state.title = found[0] as? String ?? ""
        let kind = found[1] as? String
        state.ordinary = kind == kAXStandardWindowSubrole || kind == kAXDialogSubrole && found[6] as? Bool != true
        state.minimized = found[2] as? Bool == true
        state.full = found[3] as? Bool == true
        func read(_ value: AnyObject, _ type: AXValueType, _ into: UnsafeMutableRawPointer) {
            if CFGetTypeID(value) == AXValueGetTypeID() { AXValueGetValue(value as! AXValue, type, into) }
        }
        read(found[4], .cgPoint, &at)
        read(found[5], .cgSize, &size)
        state.frame = CGRect(origin: at, size: size)
        return state
    }

    private func put(_ element: AXUIElement, _ frame: CGRect) {
        var at = frame.origin, size = frame.size
        // The size again, because on a smaller monitor the first one is cut.
        for (name, value) in [(kAXSizeAttribute, AXValueCreate(.cgSize, &size)), (kAXPositionAttribute, AXValueCreate(.cgPoint, &at)),
                              (kAXSizeAttribute, AXValueCreate(.cgSize, &size))] {
            if let value { set(element, name, value) }
        }
    }

    // MARK: To the front

    private static let done: UInt8 = 0, here: UInt8 = 1, gone: UInt8 = 2, failed: UInt8 = 3

    private func bring(_ id: UInt16) -> UInt8 {
        guard let window = windows.first(where: { $0.id == id }), let app = NSRunningApplication(processIdentifier: window.pid),
              !app.isTerminated else { return Self.gone }
        let process = AXUIElementCreateApplication(window.pid)
        if let element = window.element {
            guard let state = state(element) else { return mute.isEmpty ? Self.gone : Self.failed }
            guard may(), let came = come(element, state) else { return Self.failed }
            if app.isHidden { app.unhide() }
            if state.minimized { minimize(element, false) }
            return !front(app, process, element) ? Self.failed : came ? Self.done : Self.here
        }
        if let entry = window.entry {
            // The menu may have changed since, and then this entry can be another window.
            guard value(entry, kAXTitleAttribute) as? String == window.title else { return mute.isEmpty ? Self.gone : Self.failed }
            if app.isHidden, may() { app.unhide() }
            guard act(entry, { AXUIElementPerformAction(entry, kAXPressAction as CFString) }) else { return Self.failed }
        } else if let url = app.bundleURL {
            // As a click in the Dock: macOS changes to its Space, or the program opens a window.
            guard may() else { return Self.failed }
            let opened = DispatchSemaphore(value: 0)
            open(url) { _ in opened.signal() }
            while opened.wait(timeout: .now() + 0.05) == .timedOut && Self.now < until && may() {}
        }
        guard front(app, process, nil) else { return Self.failed }
        guard let shown = element(process, kAXFocusedWindowAttribute), let state = state(shown) else {
            return screens().count > 1 ? Self.failed : Self.here // Nobody knows on which monitor.
        }
        return come(shown, state).map { $0 ? Self.done : Self.here } ?? Self.failed
    }

    /// Whether the program, and this window of it, got the keyboard.
    private func front(_ app: NSRunningApplication, _ process: AXUIElement, _ window: AXUIElement?) -> Bool {
        var step = 0
        while Self.now < until, mute.isEmpty, may() {
            if step % 20 == 0 {
                if let window {
                    set(window, kAXMainAttribute, kCFBooleanTrue)
                    _ = act(window) { AXUIElementPerformAction(window, kAXRaiseAction as CFString) }
                }
                set(process, kAXFrontmostAttribute, kCFBooleanTrue)
                if step > 0, may() { app.activate() }
            }
            step += 1
            Thread.sleep(forTimeInterval: 0.025)
            if value(process, kAXFrontmostAttribute) as? Bool == true,
               window == nil || element(process, kAXFocusedWindowAttribute) == window { return true }
        }
        return false
    }

    /// Whether a window on another monitor came to the shared one. It returns in `leave`. `nil` if it can't come, as in full screen.
    private func come(_ element: AXUIElement, _ state: State) -> Bool? {
        let screens = self.screens(), frames = screens.map(\.1)
        guard screens.count > 1, let target = screens.first(where: { $0.0 == display })?.1,
              let from = Self.monitor(state.frame, frames), screens[from].0 != display else { return false }
        guard !state.full, may() else { return nil }
        if !moved.contains(where: { $0.element == element }) {
            moved.append(Moved(element: element, frame: state.frame, minimized: state.minimized))
        }
        put(element, Self.fit(state.frame, from: frames[from], into: target))
        let now = self.state(element).flatMap { Self.monitor($0.frame, frames) }
        return now.map { screens[$0].0 == display } == true ? true : nil
    }

    /// As far from the upper left as before, but whole.
    static func fit(_ frame: CGRect, from: CGRect, into: CGRect) -> CGRect {
        let room = CGRect(x: into.minX, y: into.minY + 40, width: into.width, height: into.height - 40) // Below the menu bar.
        let size = CGSize(width: min(frame.width, room.width), height: min(frame.height, room.height))
        func place(_ at: Double, _ low: Double, _ high: Double) -> Double { max(low, min(at, high)) }
        return CGRect(x: place(room.minX + frame.minX - from.minX, room.minX, room.maxX - size.width),
                      y: place(into.minY + frame.minY - from.minY, room.minY, room.maxY - size.height), width: size.width, height: size.height)
    }

    /// Those that are still here go back, unless their monitor is gone. What still opens stays where it is.
    private func leave() {
        let screens = self.screens()
        for one in moved {
            begin { true } // For each, as several into the Dock take a while.
            guard let state = state(one.element), !state.full, let now = Self.monitor(state.frame, screens.map(\.1)),
                  screens[now].0 == display, Self.monitor(one.frame, screens.map(\.1)) != nil else { continue }
            put(one.element, one.frame)
            if one.minimized { minimize(one.element, true) }
        }
        moved = []
        forget()
    }

    /// Titles stay only as long as the list.
    private func forget() { (windows, menus, silent) = ([], [:], [:]) }

    // MARK: Programs

    /// Its number, for as long as Lumen shares this Mac.
    private func place(_ url: URL, _ name: String?) -> Int {
        let url = url.standardizedFileURL
        if let known = programs.firstIndex(where: { $0.url == url }) { return known }
        programs.append(Program(url: url, name: name ?? Self.name(url)))
        return programs.count - 1
    }

    private static func name(_ url: URL) -> String {
        let name = FileManager.default.displayName(atPath: url.path)
        return name.hasSuffix(".app") ? String(name.dropLast(4)) : name
    }

    /// Those in the usual folders and one folder below, without helpers that never show a window.
    private func startable() -> Data {
        let files = FileManager.default, home = files.homeDirectoryForCurrentUser.appending(path: "Applications")
        let folders = [home] + ["/Applications", "/System/Applications", "/System/Cryptexes/App/System/Applications"].map { URL(filePath: $0) }
        func inside(_ folder: URL) -> [URL] {
            (try? files.contentsOfDirectory(at: folder, includingPropertiesForKeys: [.isDirectoryKey], options: .skipsHiddenFiles)) ?? []
        }
        var found = [URL(filePath: "/System/Library/CoreServices/Finder.app")]
        for entry in folders.flatMap(inside) {
            found += entry.pathExtension == "app" ? [entry] : entry.pathExtension.isEmpty ? inside(entry).filter { $0.pathExtension == "app" } : []
        }
        var seen = Set<String>()
        for i in programs.indices { programs[i].starts = false }
        for url in found {
            guard let info = NSDictionary(contentsOf: url.appending(path: "Contents/Info.plist")) as? [String: Any],
                  let id = info["CFBundleIdentifier"] as? String, id != Bundle.main.bundleIdentifier,
                  !["LSUIElement", "LSBackgroundOnly"].contains(where: {
                      (info[$0] as? NSNumber)?.boolValue ?? (info[$0] as? NSString)?.boolValue ?? false
                  }), seen.insert(id).inserted else { continue }
            programs[place(url, Self.name(url))].starts = true
        }
        var out = Data()
        let all = programs.indices.filter { programs[$0].starts }
        for i in all.sorted(by: { programs[$0].name.localizedStandardCompare(programs[$1].name) == .orderedAscending }).prefix(500) {
            out.name(i, programs[i].name)
        }
        return out
    }

    static func launch(_ url: URL, _ done: @escaping (pid_t?) -> Void) {
        NSWorkspace.shared.openApplication(at: url, configuration: .init()) { app, _ in done(app?.processIdentifier) }
    }

    private func start(_ id: Int, _ answer: @escaping (Data) -> Void) {
        let session = sessions.load(ordering: .relaxed)
        guard programs.indices.contains(id), programs[id].starts, may(), lasts(session)() else { return answer(Data([Self.failed])) }
        open(programs[id].url) { [self] pid in
            queue.async { [self] in
                answer(Data([pid == nil ? Self.failed : Self.done]))
                if let pid { arrive(pid, until: Date() + 20, session) }
            }
        }
    }

    /// Its first window belongs here, wherever the program opens it, but only in the same session.
    private func arrive(_ pid: pid_t, until: Date, _ session: Int) {
        queue.asyncAfter(deadline: .now() + 0.25) { [self] in
            let may = lasts(session)
            guard may(), Date() < until, screens().count > 1 else { return }
            begin(may, for: 0.5)
            let found = elements(pid).lazy.compactMap { one in self.state(one).map { (one, $0) } }.first { $0.1.ordinary }
            guard let (element, state) = found else { return arrive(pid, until: until, session) }
            _ = come(element, state)
        }
    }

    /// A PNG of 96 by 96 pixels.
    static func icon(_ url: URL) -> Data? {
        guard let picture = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: 96, pixelsHigh: 96, bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true,
                                             isPlanar: false, colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0),
              let context = NSGraphicsContext(bitmapImageRep: picture) else { return nil }
        NSGraphicsContext.saveGraphicsState()
        defer { NSGraphicsContext.restoreGraphicsState() }
        NSGraphicsContext.current = context
        context.imageInterpolation = .high
        NSWorkspace.shared.icon(forFile: url.path).draw(in: NSRect(x: 0, y: 0, width: 96, height: 96))
        return picture.representation(using: .png, properties: [:])
    }
}

private extension Data {
    mutating func number(_ value: Int) { append(contentsOf: [UInt8(value >> 8 & 255), UInt8(value & 255)]) }
    /// Cut here so that the length fits one byte. The library cuts it once more, between letters.
    mutating func text(_ value: String) {
        let bytes = Array(String(decoding: value.utf8.prefix(240), as: UTF8.self).utf8)
        append(UInt8(bytes.count))
        append(contentsOf: bytes)
    }
    mutating func name(_ id: Int, _ value: String) { number(id); text(value) }
}
