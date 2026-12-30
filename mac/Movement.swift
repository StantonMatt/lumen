import CoreGraphics

/// How finely the encoder may draw. After a few letters it draws a page very finely. Scrolling on from there, each picture is as
/// large as a page, and takes so long that the next one can't reuse much of it and is as large again. So a movement is drawn no
/// finer than it runs anyway, and a page that was fine before gets fine again afterwards.
struct Movement {
    private(set) var large = false
    /// Whether the last picture was drawn no finer than a movement, and nothing has made it finer since.
    private(set) var coarse = false
    private var last = -1.0, twice = false
    private var steps = false // Whether the repeats belong to a new page on a slower link.
    private var sharp = false, late = -1.0, letters = 0, repeats = 0, due = 0.0, quick = true

    /// The screen has changed. `waiting` if the picture before hasn't been encoded yet.
    mutating func changed(_ rects: [CGRect], of size: CGSize, waiting: Bool, at now: Double) {
        if rects.reduce(0, { $0 + $1.width * $1.height }) * 4 >= size.width * size.height {
            (large, twice, last) = (true, now - last < 0.05, now)
        } else if !waiting { large = false }
        if large || !quick { due = now + (quick ? 0.1 : 1) } // Otherwise letters would bring the sharpness, and come later.
    }

    /// Whether the change is a new page, as far as one can tell. Two large ones within 50 ms are a movement.
    func page(sinceInput: Double, at now: Double) -> Bool { large && !twice && sinceInput >= 0.25 && now >= late }

    /// A movement came before the page was complete. Like one whose first picture was late.
    mutating func interrupts(at now: Double) { late = now + 0.3 }

    /// The finest quantizer for a part of a page, or on a slower link for a whole one. The encoder draws a part like any small
    /// change, so very finely. A slower link would take seconds for that, so there it's drawn like a movement, and gets fine
    /// once it's complete.
    mutating func part(bitrate: Int, at now: Double) -> Int {
        (large, sharp, quick) = (false, false, bitrate > 8_000_000)
        guard !quick else {
            (coarse, letters) = (false, letters + 1)
            return 1
        }
        (letters, repeats, steps, due) = (0, 10, true, now + 0.1) // A letter after the page still puts it off.
        return 30
    }

    /// Whether the same picture should go out again now, to get sharper.
    func again(at now: Double) -> Bool { repeats > 0 && now >= due }

    /// The finest quantizer for the next picture, 1 for no limit, and whether it belongs to a movement. `new` if it's no repeat.
    mutating func next(new: Bool, sinceInput: Double, sinceKey: Double, bitrate: Int, at now: Double) -> (finest: Int, moves: Bool) {
        quick = bitrate > 8_000_000
        guard new else {
            // A new page on a slower link gets a little sharper each time, so that a letter never waits for much. The last three
            // are free.
            let finest = quick || !steps || repeats < 4 ? 1 : 8 + 2 * repeats
            sharp = sharp || repeats == 1 // Only by the last repeat, not by a picture that answers a loss.
            repeats = max(0, repeats - 1)
            (large, coarse, due) = (false, false, now + (quick ? 0 : steps ? 0.12 : 0.25)) // Letters go first on a slower link.
            return (finest, false)
        }
        // Page Down only counts on a fine page. Any other runs well by itself, and the limit would leave it softer.
        let key = sinceKey < 0.25
        // A page that still has steps wasn't fine yet, so nothing is owed to it once something moves. One of them right before
        // the next page would let the rate drop, and after a loss that page then takes a second.
        if large && steps { repeats = 0 }
        let fine = letters >= 4 || repeats > 0 || key && sharp
        if large { sharp = false }
        // Without such an input, a movement looks like a new page until its first picture was late.
        guard large, sinceInput < 0.25 || fine && key || now < late else {
            if !large { letters += 1 }
            coarse = false
            return (1, large)
        }
        if fine { (repeats, steps) = (8, false) }
        (letters, coarse) = (0, repeats == 0)
        return (30, true)
    }

    /// A picture of a movement keeps the link busy for so many seconds.
    mutating func took(_ seconds: Double, asked: Double) {
        if quick && seconds > 0.05 { late = asked + 0.3 }
    }
}
