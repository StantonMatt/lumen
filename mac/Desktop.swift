import AppKit
import Security

func validAddress(_ value: String) -> Bool {
    guard !value.isEmpty, !value.utf8.contains(0) else { return false }
    var v4 = in_addr(), v6 = in6_addr()
    if inet_pton(AF_INET, value, &v4) == 1 {
        return withUnsafeBytes(of: v4) { $0[0] == 100 && (64...127).contains($0[1]) }
    }
    if inet_pton(AF_INET6, value, &v6) == 1 {
        return withUnsafeBytes(of: v6) { $0.starts(with: [0xfd, 0x7a, 0x11, 0x5c, 0xa1, 0xe0]) }
    }
    let name = value.hasSuffix(".") ? value.dropLast() : value[...]
    return name.utf8.count <= 253 && name.contains(where: \.isLetter)
        && name.split(separator: ".", omittingEmptySubsequences: false).allSatisfy { label in
            (1...63).contains(label.utf8.count) && label.first != "-" && label.last != "-"
                && label.allSatisfy { $0.isASCII && ($0.isLetter || $0.isNumber || $0 == "-") }
        }
}

// The timer updates the UI. The clock also covers a suspended app or a sleeping Mac.
enum Comparison {
    case waiting, visible(ContinuousClock.Instant), approved(ContinuousClock.Instant)

    mutating func show(_ code: String, at now: ContinuousClock.Instant = .now) -> Bool {
        guard case .waiting = self, code.utf8.count == 6,
              code.utf8.allSatisfy({ (48...57).contains($0) }) else { return false }
        self = .visible(now + .seconds(120))
        return true
    }

    mutating func approve(at now: ContinuousClock.Instant = .now) -> Bool {
        guard case let .visible(expiry) = self, now < expiry else { return false }
        self = .approved(expiry)
        return true
    }

    func canSave(at now: ContinuousClock.Instant = .now) -> Bool {
        guard case let .approved(expiry) = self else { return false }
        return now < expiry
    }
}

struct Desktop: Codable {
    let address: String
    let credentials: Data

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
        guard validAddress(desktop.address), !desktop.credentials.isEmpty else { throw CocoaError(.fileReadCorruptFile) }
        return desktop
    }

    func save() throws {
        guard validAddress(address), !credentials.isEmpty else { throw CocoaError(.fileWriteUnknown) }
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
