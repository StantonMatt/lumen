import AppKit
import Security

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
        let choices = rows.compactMap { Candidate(String($0)) }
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

    // Replace the entire record in one update, so a failed re-pair keeps the old pin.
    private static let key: [CFString: Any] = [
        kSecClass: kSecClassGenericPassword, kSecAttrService: "org.lumen.client", kSecAttrAccount: "desktop"
    ]

    static func load() throws -> Desktop? {
        var query = key, result: CFTypeRef?
        query[kSecReturnData] = true
        let status = SecItemCopyMatching(query as CFDictionary, &result)
        if status == errSecItemNotFound { return nil }
        guard status == errSecSuccess, let bytes = result as? Data else { throw CocoaError(.fileReadNoPermission) }
        let desktop = try JSONDecoder().decode(Self.self, from: bytes)
        guard desktop.valid else { throw CocoaError(.fileReadCorruptFile) }
        return desktop
    }

    func save() throws {
        guard valid else { throw CocoaError(.fileWriteUnknown) }
        let bytes = try JSONEncoder().encode(self)
        var status = SecItemUpdate(Self.key as CFDictionary, [kSecValueData: bytes] as CFDictionary)
        if status == errSecItemNotFound {
            var entry = Self.key
            entry[kSecValueData] = bytes
            entry[kSecAttrAccessible] = kSecAttrAccessibleWhenUnlockedThisDeviceOnly
            status = SecItemAdd(entry as CFDictionary, nil)
        }
        guard status == errSecSuccess else { throw CocoaError(.fileWriteNoPermission) }
    }

    static func forget() -> Bool {
        let status = SecItemDelete(key as CFDictionary)
        return status == errSecSuccess || status == errSecItemNotFound
    }
}

final class Clipboard {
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
            .init("org.chromium.source-url"), .init("org.nspasteboard.source")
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
        guard let text = items[0].string(forType: .string) else { return false }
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
