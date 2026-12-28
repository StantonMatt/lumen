import CoreGraphics

/// How finely the encoder may draw. After a few letters it draws a page very finely. Scrolling on from there, each picture is as
/// large as a page, and takes so long that the next one can't reuse much of it and is as large again. So a movement is drawn no
/// finer than it runs anyway, and a page that was fine before gets fine again afterwards.
struct Movement {
    private var large = false, sharp = false, late = -1.0, letters = 0, repeats = 0, due = 0.0, quick = true

    /// The screen has changed. `waiting` if the picture before hasn't been encoded yet.
    mutating func changed(_ rects: [CGRect], of size: CGSize, waiting: Bool, at now: Double) {
        large = rects.reduce(0) { $0 + $1.width * $1.height } * 4 >= size.width * size.height || waiting && large
        if large || !quick { due = now + (quick ? 0.1 : 1) } // Otherwise letters would bring the sharpness, and come later.
    }

    /// Whether the same picture should go out again now, to get sharper.
    func again(at now: Double) -> Bool { repeats > 0 && now >= due }

    /// The finest quantizer for the next picture, 1 for no limit, and whether it belongs to a movement. `new` if it's no repeat.
    mutating func next(new: Bool, sinceInput: Double, sinceKey: Double, bitrate: Int, at now: Double) -> (finest: Int, moves: Bool) {
        quick = bitrate > 8_000_000
        guard new else {
            sharp = sharp || repeats == 1 // Only by the last repeat, not by a picture that answers a loss.
            repeats = max(0, repeats - 1)
            (large, due) = (false, now + (quick ? 0 : 0.25)) // Letters go first on a slower link.
            return (1, false)
        }
        // Page Down only counts on a fine page. Any other runs well by itself, and the limit would leave it softer.
        let key = sinceKey < 0.25, fine = letters >= 4 || repeats > 0 || key && sharp
        if large { sharp = false }
        // Without such an input, a movement looks like a new page until its first picture was late.
        guard large, sinceInput < 0.25 || fine && key || now < late else {
            if !large { letters += 1 }
            return (1, large)
        }
        if fine { repeats = 8 }
        letters = 0
        return (30, true)
    }

    /// A picture of a movement keeps the link busy for so many seconds.
    mutating func took(_ seconds: Double, asked: Double) {
        if quick && seconds > 0.05 { late = asked + 0.3 }
    }
}
