/// Which pictures the viewer has for sure, so that after a loss a small one that builds on such a picture will do instead of a key
/// picture. The encoder has to hear of them all the time. Only then does it still have the last one when it's needed, however old.
struct Repairs {
    private struct Picture { let id: UInt32, number: Int, token: Int }
    private var sent = [Picture](), shown = [Picture](), last = 0

    /// Whether the encoder has anything to build a repair on.
    var ready: Bool { !shown.isEmpty }

    /// Picture `id` has left.
    mutating func left(_ id: UInt32, _ head: HostEncoder.Head?, token: Int?) {
        guard let head else { return }
        if head.back == 0 { (sent, shown) = ([], []) } // The encoder has forgotten what was before.
        last = head.number
        if let token { sent.append(Picture(id: id, number: head.number, token: token)) }
        if sent.count > 64 { sent.removeFirst() }
    }

    /// The viewer has shown picture `id`. What the encoder has to hear of that, if anything. It takes no notice of one that was
    /// more than ten pictures ago, and up to one is underway.
    mutating func seen(_ id: UInt32) -> Int? {
        guard let i = sent.firstIndex(where: { $0.id == id }) else { return nil }
        let picture = sent[i]
        sent.removeFirst(i + 1)
        guard (last - picture.number) & 2047 <= 8 else { return nil }
        shown = shown.suffix(7) + [picture]
        return picture.token
    }

    /// The picture that this one builds on, if the viewer has it.
    func base(_ head: HostEncoder.Head?) -> UInt32? {
        guard let head, head.back > 0 else { return nil }
        return shown.last { ($0.number + head.back - head.number) & 2047 == 0 }?.id
    }

    /// The finest quantizer for a repair. In a movement it's gone at once, and drawn like this it's smaller than a key picture
    /// even if nothing of the older one can be used again. On a still page it brings only what got lost, not more sharpness.
    static func limit(_ finest: Int, moves: Bool, last: Int?) -> Int { max(finest, moves ? 36 : last ?? 30) }
}
