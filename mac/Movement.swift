import CoreGraphics

/// How finely the encoder may draw. After a few letters it draws a page very finely. Scrolling on from there, each picture is as
/// large as a page, and takes so long that the next one can't reuse much of it and is as large again. So a movement is drawn no
/// finer than it runs anyway. Afterwards the same picture goes out again until it's sharp: always on a fast link, on a slower
/// one if the page was fine before.
struct Movement {
    private(set) var large = false
    /// Whether the last picture was drawn no finer than a movement, and nothing has made it finer since.
    private(set) var coarse = false
    private var last = -1.0, twice = false
    private var steps = false // Whether the repeats belong to a new page on a slower link.
    private(set) var sharp = false // From there the encoder would draw the next large picture very finely too.
    private var rough = false // Whether the parts of a page are drawn like a movement for that reason.
    private var late = -1.0, letters = 0, repeats = 0, due = 0.0, quick = true
    private var interrupted = false // Whether the page was fine when the movement began.
    private var soft = false // Whether something has changed that a single picture doesn't make sharp.
    private var small = 0, better = false // Repeats in a row that hardly had anything to add, and whether any had.
    private var letter = false, wrote = -1.0 // Whether a small change came right after a key or a click, and the last one.
    private var half = false // Whether the last repeat went only half as far.
    /// How finely the last picture is drawn, if anybody knows. The encoder gets at most 4 finer from one to the next, down to 12.
    private(set) var quantizer: Int?
    private var sent = 0

    /// The screen has changed. `waiting` if the picture before hasn't been encoded yet, `typing` right after a key or a click.
    mutating func changed(_ rects: [CGRect], of size: CGSize, waiting: Bool, typing: Bool, at now: Double) {
        let area = rects.reduce(0, { $0 + $1.width * $1.height }), all = size.width * size.height
        if area * 4 >= all {
            (large, twice, last) = (true, now - last < 0.05, now)
        } else if !waiting { large = false }
        if area * 32 >= all { soft = true } // More than a line or two, such as a small window.
        letter = typing && area * 32 < all
        if letter { wrote = now }
        // On a slower link letters go first. But a blinking cursor may not put the sharpness off, and typing not for ever.
        if large || quick && soft { due = now + (quick ? 0.1 : 1) } else if !quick && typing { due = max(due, min(now + 0.25, last + 2)) }
        // On a fast link there is room for one repeat right after a letter. A second one would be in the way of the next.
        if quick && letter { due = max(min(due, now), last + 0.1) }
    }

    /// Whether the change is a new page, as far as one can tell. Two large ones within 50 ms are a movement.
    func page(sinceInput: Double, at now: Double) -> Bool { large && !twice && sinceInput >= 0.25 && now >= late }

    /// A movement came before the page was complete. Like one whose first picture was late.
    mutating func interrupts(at now: Double) { late = now + 0.3 }

    /// The finest quantizer for a part of a page, or on a slower link for a whole one. The encoder draws a part like any small
    /// change, so very finely. A slower link would take seconds for that, so there it's drawn like a movement, and gets fine
    /// once it's complete.
    mutating func part(bitrate: Int, at now: Double) -> Int {
        if sharp { rough = true }
        (large, sharp, quick) = (false, false, bitrate > 8_000_000)
        guard !quick else {
            (coarse, letters) = (false, letters + 1)
            sharpen(at: now)
            return rough ? 30 : 1
        }
        (letters, repeats, steps, small, better, interrupted, soft, due) = (0, 16, true, 0, false, false, false, now + 0.1) // A letter after the page still puts it off.
        return 30
    }

    private var stair: Int { max(10, 3 * repeats - 20) }

    /// Whether the same picture should go out again now, to get sharper.
    func again(at now: Double) -> Bool { repeats > 0 && now >= due }

    /// On a fast link, what the viewer has now gets sharp once nothing large has changed for a moment. On a slower one only after
    /// a loss, whose answer is a whole coarse picture. It then goes the way of a new page.
    mutating func sharpen(at now: Double, lost: Bool = false) {
        soft = false
        guard quick || lost else { return }
        (repeats, steps, small, better, due) = (quick ? 16 : 20, !quick, 0, false, now + 0.1)
    }

    /// A picture goes to the encoder, `whole` if it's new all over. The next one may come before anybody can read how finely this
    /// one is drawn, so until then that's reckoned. Returns its number.
    mutating func sending(_ finest: Int, whole: Bool) -> Int {
        quantizer = whole ? nil : quantizer.map { max(finest, 12, $0 - 4) }
        sent += 1
        return sent
    }

    /// The encoder has drawn this one so finely. Only the last one counts.
    mutating func drawn(_ quantizer: Int?, number: Int) {
        if number == sent { self.quantizer = quantizer }
    }

    /// The size of such a repeat. The encoder makes a few large ones, each 3 to 4 dB better, and the page is sharp once several in
    /// a row are small. Not after one or two: at a low rate, up to five came before the next large one, and more after the large
    /// answer to a loss, before the first.
    mutating func repeated(_ bytes: Int) {
        guard repeats > 0, quick != steps else { return }
        if bytes > (half ? 3_000 : 6_000) { (small, better, sharp) = (0, true, quick) } else if quick || better { small += 1 }
        if small >= (steps ? 6 : 4), !steps || repeats < 11 { (repeats, interrupted, sharp) = (0, false, true) }
        if steps && better && repeats > 0 { repeats = max(repeats, 7 - small) } // For as long as it helps.
    }

    /// The encoder left such a repeat out. After a large picture it takes only every second or fourth one for a while, however
    /// long the wait between them, so the same one goes again at once.
    mutating func left() {
        if repeats > 0 { (repeats, due) = (repeats + 1, due - 0.12) } // Still after a letter that has come since.
    }

    /// The finest quantizer for the next picture, 1 for no limit, and whether it belongs to a movement. `new` if it's no repeat.
    mutating func next(new: Bool, sinceInput: Double, sinceKey: Double, bitrate: Int, at now: Double) -> (finest: Int, moves: Bool) {
        quick = bitrate > 8_000_000
        rough = false
        guard new else {
            // On a slower link a page gets a little sharper each time, so that a letter never waits for much: a new one from 28
            // on, the coarse answer to a loss from 40 on.
            // On a fast one a step while somebody types goes half as far, so that it's out before the next letter.
            half = quick && quantizer != nil && now - wrote < 0.25
            let finest = steps && !quick ? stair : half ? max(1, quantizer! - 2) : 1
            if !quick && !steps { repeats = min(repeats, 8) }
            if repeats == 1 { (sharp, interrupted) = (true, false) } // Not by a picture that answers a loss.
            repeats = max(0, repeats - 1)
            (large, coarse) = (false, false)
            due = quick ? max(now, wrote + 0.25) : now + (steps ? 0.12 : 0.25) // Letters go first.
            return (finest, false)
        }
        // A letter would bring the sharpness of the whole page, and come as late as that. So it's drawn as finely as the page is
        // by now. Any coarser, and the repeats would have to start again from there. They do the rest, unless they can't go
        // because something is always on its way to the viewer.
        if letter && !large && !soft && repeats > 0 && now < due + 1 { return (steps ? stair : quantizer ?? 30, false) }
        // Page Down only counts on a fine page. Any other runs well by itself, and the limit would leave it softer.
        let key = sinceKey < 0.25
        // A page that still has steps wasn't fine yet, so nothing is owed to it once something moves. One of them right before
        // the next page would let the rate drop, and after a loss that page then takes a second.
        if large && steps { repeats = 0 }
        let fine = letters >= 4 || interrupted || key && sharp
        if large {
            if quick && sharp { late = now + 0.3 } // The first picture and the next ones, or one of them would be a large one.
            sharp = false
        }
        if large || soft { sharpen(at: now) }
        // Without such an input, a movement looks like a new page until its first picture was late.
        guard large, sinceInput < 0.25 || fine && key || now < late else {
            if !large { letters += 1 }
            coarse = false
            return (1, large)
        }
        if fine { (repeats, steps, interrupted) = (quick ? 16 : 8, false, true) }
        (letters, coarse) = (0, !fine)
        return (30, true)
    }

    /// A picture of a movement keeps the link busy for so many seconds.
    mutating func took(_ seconds: Double, asked: Double) {
        if quick && seconds > 0.05 { late = asked + 0.3 }
    }
}
