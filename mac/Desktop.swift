import AppKit
import Security
import Synchronization

private func tailnetIP(_ value: String) -> Bool {
    guard !value.isEmpty, !value.utf8.contains(0) else { return false }
    var v4 = in_addr(), v6 = in6_addr()
    if inet_pton(AF_INET, value, &v4) == 1 {
        return withUnsafeBytes(of: v4) { $0[0] == 100 && (64...127).contains($0[1]) }
    }
    if inet_pton(AF_INET6, value, &v6) == 1 {
        return withUnsafeBytes(of: v6) { $0.starts(with: [0xfd, 0x7a, 0x11, 0x5c, 0xa1, 0xe0]) }
    }
    return false
}

func validAddress(_ value: String) -> Bool {
    if tailnetIP(value) { return true }
    let name = value.hasSuffix(".") ? value.dropLast() : value[...]
    return name.utf8.count <= 253 && name.contains(where: \.isLetter)
        && name.split(separator: ".", omittingEmptySubsequences: false).allSatisfy { label in
            (1...63).contains(label.utf8.count) && label.first != "-" && label.last != "-"
                && label.allSatisfy { $0.isASCII && ($0.isLetter || $0.isNumber || $0 == "-") }
        }
}

struct Candidate {
    let name: String
    let token: String
    let ip: String
    var phone = false
    var id: Substring { token.split(separator: "/")[1] }

    init?(_ token: String) {
        let parts = token.split(separator: "/", omittingEmptySubsequences: false)
        guard parts.count == 3, let name = parts.first, (1...63).contains(name.utf8.count),
              name.first != "-", name.last != "-",
              name.allSatisfy({ $0.isASCII && ($0.isLowercase || $0.isNumber || $0 == "-") }),
              (1...96).contains(parts[1].utf8.count),
              parts[1].allSatisfy({ $0.isASCII && ($0.isLetter || $0.isNumber) }),
              tailnetIP(String(parts[2])) else { return nil }
        self.name = String(name)
        self.token = token
        ip = String(parts[2])
    }

    static func snapshot(_ text: String) -> [Candidate]? {
        if text.isEmpty { return [] }
        let rows = text.split(separator: "\n", omittingEmptySubsequences: false)
        let choices = rows.compactMap { row -> Candidate? in
            let phone = row.hasSuffix("/phone")
            var choice = Candidate(String(phone ? row.dropLast(6) : row))
            choice?.phone = phone
            return choice
        }
        guard choices.count == rows.count, Set(choices.map(\.name)).count == rows.count else { return nil }
        return choices
    }

    // Read only a literal identity path. Never run host aliases, Match exec or proxies.
    func sshArguments(_ config: String) -> [String] {
        var args = ["-F", "none", "-T", "-x", "-a", "-oBatchMode=yes", "-oConnectTimeout=5",
                    "-oStrictHostKeyChecking=yes", "-oUpdateHostKeys=no", "-oClearAllForwardings=yes",
                    "-oIdentityAgent=none", "-oIdentitiesOnly=yes", "-oPreferredAuthentications=publickey",
                    "-oPubkeyAcceptedAlgorithms=-sk-*"]
        var selected = false
        for line in config.split(whereSeparator: \.isNewline) {
            let fields = line.prefix { $0 != "#" }.split(whereSeparator: \.isWhitespace)
            switch fields.first?.lowercased() {
            case "host": selected = fields.dropFirst().contains { $0 == name || $0 == ip }
            case "match", "include": selected = false
            case "identityfile" where selected && fields.count == 2:
                let key = fields[1]
                if key.hasPrefix("~/.ssh/") && !key.contains("%") && !key.contains("$") {
                    args += ["-i", String(key)]
                }
            default: break
            }
        }
        return args + ["--", ip, #"exec "$HOME/.local/bin/lumen" pair --approve"#]
    }

    func paired(_ credentials: Data) -> Desktop {
        Desktop(address: name, credentials: credentials, target: token)
    }
}

struct Desktop: Codable {
    let address: String
    let credentials: Data
    let target: String?

    var valid: Bool {
        guard !credentials.isEmpty else { return false }
        if let target { return Candidate(target)?.name == address }
        return validAddress(address)
    }

    /// The Tailscale node ID, or the address of a pairing saved before node IDs.
    var key: String { target.flatMap(Candidate.init).map { String($0.id) } ?? "@" + address.lowercased() }
    var account: String { "desktop:" + key }

    func same(as candidate: Candidate) -> Bool {
        key == candidate.id || target == nil && (address.lowercased() == candidate.name || address == candidate.ip)
    }
}

/// The login keychain. Each write replaces one whole record, so a failed re-pair keeps the old pin.
protocol Vault {
    func accounts() throws -> [String]
    func read(_ account: String) throws -> Data?
    func write(_ account: String, _ data: Data) throws
    func delete(_ account: String) -> Bool
}

struct Pairing {
    let desktop: Desktop
    var accounts: [String]
}

struct Allowed: Codable {
    struct Device: Codable { let name: String, node: String, ip: String, certificate: [UInt8] }
    var devices: [Device]

    static func read(_ pins: Data?) throws -> [Device] {
        guard let pins else { return [] }
        return try JSONDecoder().decode(Self.self, from: pins).devices
    }
}

extension Vault {
    // Only when the listener has joined. While live, Rust updates the pins and closes a revoked session.
    func revoke(_ node: String) throws -> [Allowed.Device] {
        var allowed = try Allowed.read(read("host-grants"))
        guard let index = allowed.firstIndex(where: { $0.node == node }) else { return allowed }
        allowed.remove(at: index)
        try write("host-grants", JSONEncoder().encode(Allowed(devices: allowed)))
        return allowed
    }

    // The single record from earlier versions stays until its desktop is saved again or forgotten.
    func pairings() throws -> [Pairing] {
        var found = [String: Pairing]()
        for account in try accounts().sorted() {
            // A crash during commit can leave staged credentials. Never use them to connect.
            if account.hasPrefix("pending:") { _ = delete(account); continue }
            guard account == "desktop" || account.hasPrefix("desktop:") else { continue }
            guard let bytes = try read(account) else { continue }
            let desktop = try JSONDecoder().decode(Desktop.self, from: bytes)
            guard desktop.valid, account == "desktop" || account == desktop.account else {
                throw CocoaError(.fileReadCorruptFile)
            }
            found[desktop.key] = Pairing(desktop: desktop, accounts: (found[desktop.key]?.accounts ?? []) + [account])
        }
        return Array(found.values)
    }

    func save(_ desktop: Desktop, replacing old: [String]) throws {
        guard desktop.valid, desktop.target != nil else { throw CocoaError(.fileWriteUnknown) }
        // Replace a legacy record in place. A separate add and delete can leave two identities.
        let account = old == ["desktop"] ? "desktop" : desktop.account
        try write(account, JSONEncoder().encode(desktop))
        for other in old where other != account {
            guard delete(other) else { throw CocoaError(.fileWriteNoPermission) }
        }
    }
}

struct Keychain: Vault {
    private func query(_ account: String? = nil) -> [CFString: Any] {
        var query: [CFString: Any] = [kSecClass: kSecClassGenericPassword, kSecAttrService: "org.lumen.client"]
        query[kSecAttrAccount] = account
        return query
    }

    private func copy(_ query: [CFString: Any]) throws -> CFTypeRef? {
        var result: CFTypeRef?
        let status = SecItemCopyMatching(query as CFDictionary, &result)
        if status == errSecItemNotFound { return nil }
        guard status == errSecSuccess else { throw CocoaError(.fileReadNoPermission) }
        return result
    }

    func accounts() throws -> [String] {
        var all = query()
        all[kSecMatchLimit] = kSecMatchLimitAll
        all[kSecReturnAttributes] = true
        let items = try copy(all) as? [[CFString: Any]] ?? []
        return items.compactMap { $0[kSecAttrAccount] as? String }
    }

    func read(_ account: String) throws -> Data? {
        var one = query(account)
        one[kSecReturnData] = true
        return try copy(one) as? Data
    }

    func write(_ account: String, _ data: Data) throws {
        var status = SecItemUpdate(query(account) as CFDictionary, [kSecValueData: data] as CFDictionary)
        if status == errSecItemNotFound {
            var entry = query(account)
            entry[kSecValueData] = data
            entry[kSecAttrAccessible] = kSecAttrAccessibleWhenUnlockedThisDeviceOnly
            status = SecItemAdd(entry as CFDictionary, nil)
        }
        guard status == errSecSuccess else { throw CocoaError(.fileWriteNoPermission) }
    }

    func delete(_ account: String) -> Bool {
        let status = SecItemDelete(query(account) as CFDictionary)
        return status == errSecSuccess || status == errSecItemNotFound
    }
}

/// How the latest session with a desktop ended.
struct Outcome: Codable, Equatable {
    enum Kind: Int, Codable { case you, failed, stopped, ended, inUse }
    static func disconnected(_ reason: UInt32, retrying: Bool) -> Kind {
        if reason == 3 || reason == 13 { return .inUse }
        return retrying && ![4, 7, 8, 10, 17].contains(reason) ? .failed : .ended
    }
    var kind: Kind
    var at: Date
    var duration: TimeInterval?
    var drops = 0
    var reason: String?

    var title: String { ["Disconnected by you", "Connection lost", "Connection lost", "Ended", reason ?? "In use"][kind.rawValue] }

    func detail(now: Date = Date()) -> String {
        let time = clock(at, now: now), length = duration.map(span) ?? "?"
        switch kind {
        case .you: return " · \(time) · \(length)" + (drops > 0 ? " · \(drops) drop\(drops == 1 ? "" : "s") recovered" : "")
        case .failed: return " · \(time) · after \(length)"
        case .stopped: return " · \(time) · after \(length) · stopped by you"
        case .ended: return " · \(reason ?? "") · \(time)" + (duration.map { " · " + span($0) } ?? "")
        case .inUse: return " · \(time) · \(length)"
        }
    }
}

/// What this Mac remembers about each desktop besides its pairing.
struct Info: Codable {
    var used: Date?
    var display: String?
    var refused = false
    var last: Outcome?
    var phone: Bool?, laptop: Bool?
}

func span(_ seconds: TimeInterval) -> String {
    let s = Int(seconds.rounded(.down))
    if s < 60 { return "\(s) s" }
    if s < 3600 { return "\(s / 60) min" }
    return "\(s / 3600) h" + (s % 3600 < 60 ? "" : " \(s % 3600 / 60) min")
}

func clock(_ date: Date, now: Date, calendar: Calendar = .current) -> String {
    let format = DateFormatter()
    format.calendar = calendar
    format.timeZone = calendar.timeZone
    format.locale = calendar.locale
    let days = calendar.dateComponents([.day], from: calendar.startOfDay(for: date), to: calendar.startOfDay(for: now)).day!
    if (2..<7).contains(days) { format.dateFormat = "EEE HH:mm" }
    else { format.setLocalizedDateFormatFromTemplate(days < 2 ? "Hm" : "dMMM") }
    return (days == 1 ? "Yesterday " : "") + format.string(from: date)
}

/// Statuses from the latest refresh of a paired desktop.
enum Status: Equatable {
    case ready, busy(pairing: Bool), silent, offline, refused, unknown

    init(_ code: UInt32) {
        switch code {
        case 0: self = .ready
        case 1: self = .unknown
        case 3, 11: self = .busy(pairing: code == 11)
        case 4: self = .refused
        case 12: self = .offline
        default: self = .silent
        }
    }
}

/// Whether a check knows better than the last failure. Tailscale knows whether a device is offline (12) or there, but
/// without an answer from Lumen (2). A phone keeps the hint to tap Share. An answer of any kind means it can be reached.
func outdated(_ failure: UInt32?, by code: UInt32, phone: Bool) -> Bool {
    switch (failure, code) {
    case (2, 12), (2, 0), (2, 11), (11, 0): true
    case (2, 2): !phone
    case (14, _): code != 3
    default: code == 3
    }
}

/// "studio › macbook". Where it doesn't fit, the ones in the middle go first. The one that is verified never goes, and the last
/// one stays readable, because the keys go there. A single name is left to its field.
func shortPath(_ names: [String], _ room: CGFloat, _ font: NSFont) -> String {
    func wide(_ text: String) -> CGFloat { (text as NSString).size(withAttributes: [.font: font]).width }
    func cut(_ text: String, _ room: CGFloat) -> String {
        if text.count < 5 { return text } // Nothing gained.
        var (head, tail) = (text[...], Substring())
        while wide("\(head)…\(tail)") > room, head.count + tail.count > 2 {
            if tail.isEmpty { (head, tail) = (text.prefix(text.count / 2), text.suffix(text.count - text.count / 2 - 1)) }
            else if head.count > tail.count { head.removeLast() } else { tail.removeFirst() }
        }
        return "\(head)…\(tail)"
    }
    guard names.count > 1, let first = names.first, let last = names.last else { return names.first ?? "" }
    let whole = names.joined(separator: " › ")
    if wide(whole) <= room { return whole }
    if names.count > 2, wide(first + " › … › " + last) <= room { return first + " › … › " + last }
    let arrow = names.count > 2 ? " … " : " › ", rest = arrow + last
    if wide(first + rest) <= room { return first + rest }
    let left = max(room - wide(rest), min(wide(first), wide("nnnnnn")))
    let start = wide(first) <= left ? first : cut(first, left)
    return wide(start + rest) <= room ? start + rest : start + arrow + cut(last, room - wide(start + arrow))
}

/// Found hosts stay until they miss two refreshes. New ones go at the end.
func merge(_ found: [(Candidate, Int)], _ snapshot: [Candidate]) -> [(Candidate, Int)] {
    let seen = Dictionary(snapshot.map { ($0.id, $0) }, uniquingKeysWith: { a, _ in a })
    let kept = found.compactMap { old, misses in seen[old.id].map { ($0, 0) } ?? (misses < 1 ? (old, misses + 1) : nil) }
    return kept + snapshot.filter { new in !found.contains { $0.0.id == new.id } }.map { ($0, 0) }
}

/// Keep the selection on the same row, or move to the next row that remains.
func follow(_ selected: String?, from old: [String], to new: [String]) -> String? {
    guard let selected, let index = old.firstIndex(of: selected) else { return new.contains(selected ?? "") ? selected : new.first }
    return old[index...].first(where: new.contains) ?? new.last
}

/// A sheet takes only what begins half a second after it came to the front or changed. The second click on what was there
/// before must not decide, not even where a slower double click is set.
struct Settled {
    var front = Double.infinity
    mutating func again() { front = ProcessInfo.processInfo.systemUptime }
    /// For the action itself: VoiceOver presses without an event.
    var now: Bool { takes(ProcessInfo.processInfo.systemUptime) }
    func takes(_ click: Double, after wait: Double = 0.5) -> Bool { click - wait >= front }
    /// A click, or a key that presses a button. One that is held down never does.
    func takes(_ event: NSEvent, double: Double = NSEvent.doubleClickInterval) -> Bool {
        guard event.type == .keyDown else { return takes(event.timestamp, after: event.clickCount > 1 ? max(0.5, double) : 0.5) }
        return ![36, 49, 76].contains(event.keyCode) || !event.isARepeat && takes(event.timestamp) // Return, Space, Enter
    }
}

/// Keep the title bar's colour and reading together until a new band holds for 3 s.
struct Quality {
    private var level: Int?
    private var next: (Int, Double)?

    mutating func update(rtt: Int, loss: Double, at time: Double) -> Int? {
        let band = rtt < 40 && loss < 0.01 ? 0 : rtt <= 100 && loss <= 0.05 ? 1 : 2
        guard let level, band != level else {
            (level, next) = (band, nil)
            return band
        }
        if next?.0 != band { next = (band, time) }
        guard let next, time - next.1 >= 3 else { return nil }
        (self.level, self.next) = (band, nil)
        return band
    }
}

final class Clipboard {
    private static let chromiumSource = NSPasteboard.PasteboardType("org.chromium.source-url")
    private let board: NSPasteboard
    private var seen: Int

    init(board: NSPasteboard = .general) {
        self.board = board
        seen = board.changeCount
    }

    static func permits(_ types: [NSPasteboard.PasteboardType]) -> Bool {
        let allowed: [NSPasteboard.PasteboardType] = [
            .string, .rtf, .html, .init("NSStringPboardType"), .init("public.plain-text"), .init("public.utf16-plain-text"),
            .init("public.utf16-external-plain-text"), .init("com.apple.traditional-mac-plain-text"),
            .init("com.apple.flat-rtfd"), .init("com.apple.webarchive"), .init("com.apple.WebKit.pasteboardSmartPaste"),
            chromiumSource, .init("org.nspasteboard.source")
        ]
        return types.contains(.string) && types.allSatisfy(allowed.contains)
    }

    static func valid(_ text: String) -> Bool {
        (1...65536).contains(text.utf8.count) && !text.utf8.contains(0)
    }

    func poll(_ send: (Data) -> Bool) -> Bool {
        guard seen != board.changeCount else { return true }
        seen = board.changeCount
        if board.accessBehavior == .alwaysDeny { return false }
        guard let items = board.pasteboardItems else { return false }
        guard items.count == 1, Self.permits(items[0].types) else { return true }
        // Chrome extension copies may contain passwords with no concealment marker.
        // A copy attributed to a web page cannot be distinguished from one made in a frame there.
        let item = items[0]
        if item.types.contains(Self.chromiumSource) {
            guard let source = item.string(forType: Self.chromiumSource), !source.isEmpty,
                  source.range(of: "chrome-extension:", options: [.anchored, .caseInsensitive]) == nil,
                  seen == board.changeCount else { return true }
        }
        guard let text = item.string(forType: .string) else { return false }
        guard seen == board.changeCount, Self.valid(text) else { return true }
        return send(Data(text.utf8))
    }

    func receive(_ bytes: Data) -> Bool {
        guard let text = String(data: bytes, encoding: .utf8), Self.valid(text) else { return false }
        let item = NSPasteboardItem()
        guard item.setString(text, forType: .string), item.setData(Data(), forType: .init("org.lumen.remote")) else {
            return false
        }
        // Preserve a local copy that arrived between polls.
        guard board.changeCount == seen else { return true }
        board.prepareForNewContents(with: .currentHostOnly)
        let ok = board.writeObjects([item])
        seen = board.changeCount
        return ok
    }
}

/// Whether somebody has compared the digits. It only counts while the other device shows them, and starts again after that. News
/// of that comes on the network's thread, which only ever closes this. The window opens it again once it shows the newest news.
final class Comparison: @unchecked Sendable {
    private static let open = 0, shut = 1, done = 2
    private let state = Atomic(open) // And four times how much news there has been.
    private var seen = 0 // How much of it the window has shown. Only on the main thread.

    // On the network's thread
    func news() { state.store((state.load(ordering: .sequentiallyConsistent) / 4 + 1) * 4 + Self.shut, ordering: .sequentiallyConsistent) }
    var done: Bool { state.load(ordering: .sequentiallyConsistent) % 4 == Self.done }

    // In the window
    func shown(asks: Bool) {
        seen += 1
        if asks { _ = change(Self.shut, Self.open) }
    }
    func confirm() -> Bool { change(Self.open, Self.done) }

    private func change(_ from: Int, _ to: Int) -> Bool {
        state.compareExchange(expected: seen * 4 + from, desired: seen * 4 + to, ordering: .sequentiallyConsistent).exchanged
    }
}
