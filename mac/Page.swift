import CoreVideo

/// A new page that would take long to leave goes out in parts, from the top. Each part is what the viewer has, with some more
/// rows of the newest capture. So nothing it has seen gets older again, and a letter can go ahead of the rest.
final class Page {
    private static let tile = 32
    private let width: Int, height: Int
    private var pool: CVPixelBufferPool?
    /// What the encoder got last, so what the viewer has or will have.
    private var shown: CVPixelBuffer?
    /// Of each row of tiles: which of them are new, and what they may take in bytes.
    private var tiles = [Range<Int>](), sizes = [Double]()
    /// Above this row, the viewer has the newest capture.
    private var top = 0
    /// Rows of small changes: those still to go, and those that went before their part of the page. The next part's end may
    /// not draw over them.
    private var ahead = [Range<Int>](), early = [Range<Int>](), last = 0.0, scale = 1.0, most = 0.06
    private(set) var open = false

    init(width: Int, height: Int) {
        (self.width, self.height) = (width, height)
        let attributes = [kCVPixelBufferWidthKey: width, kCVPixelBufferHeightKey: height,
                          kCVPixelBufferPixelFormatTypeKey: kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                          kCVPixelBufferIOSurfacePropertiesKey: [:] as [String: Any]] as CFDictionary
        CVPixelBufferPoolCreate(nil, nil, attributes, &pool)
    }

    /// Whether a small change goes before the next part. Ten times a second at most, or a spinner would keep the page from coming.
    func waits(at now: Double) -> Bool { open && !ahead.isEmpty && now - last > 0.1 }

    /// Something small has changed. Until the page is complete, its rows go by themselves.
    func touch(_ rects: [CGRect]) {
        guard open else { return }
        ahead += rects.compactMap { r in
            let from = min(height, max(0, Int(r.minY))), rows = from..<max(from, min(height, Int(r.maxY.rounded(.up))))
            return rows.isEmpty || r.width < 1 ? nil : rows
        }
    }

    func close() { (open, shown) = (false, nil) }

    /// The whole newest capture.
    func whole(_ newest: CVPixelBuffer) -> CVPixelBuffer {
        (open, shown, ahead) = (false, newest, [])
        return newest
    }

    /// As far as the page is, for a viewer that lost something.
    func composed(_ newest: CVPixelBuffer) -> CVPixelBuffer { shown ?? newest }

    /// A new page. Whole if it leaves within 0.1 s, a quarter faster than the encoder's rate, otherwise its first part. `coarse` if the encoder draws it like a movement. `after` a sharp page
    /// that makes the parts larger than expected, and letters would wait behind them if the link has just become slow.
    func start(_ newest: CVPixelBuffer, bitrate: Int, coarse: Bool, after sharp: Bool = false) -> (image: CVPixelBuffer, bytes: Double) {
        guard let shown, pool != nil else { return (whole(newest), 0) }
        // What a page takes on average for each step in brightness between neighbours, up to 40 a pixel. Measured.
        compare(shown, newest, bytes: coarse ? 15.5e-3 : 27e-3)
        guard sizes.reduce(0, +) * 8 > Double(bitrate) * 0.125 else { return (whole(newest), 0) }
        (open, top, scale, most, ahead, early) = (true, 0, 1, sharp ? 0.045 : 0.06, [], [])
        return part(newest, bitrate: bitrate)
    }

    /// The next part takes 45 or 60 ms to leave, going by the size of the last ones.
    func part(_ newest: CVPixelBuffer, bitrate: Int) -> (image: CVPixelBuffer, bytes: Double) {
        var row = top / Self.tile, left = Double(bitrate) * most / 8, bytes = 0.0, part = 1 - Double(top % Self.tile) / Double(Self.tile)
        while row < sizes.count {
            let size = sizes[row] * part
            if bytes > 0 && size * scale > left { break }
            (bytes, left, row, part) = (bytes + size, left - size * scale, row + 1, 1)
        }
        guard row < sizes.count else { return (whole(newest), bytes) }
        let (end, clear) = cut(newest, near: row * Self.tile)
        remember(ahead, below: end)
        compose(newest, [top..<end] + ahead + early.filter { $0.overlaps(end..<clear) }, below: clear)
        top = end
        return (shown!, bytes)
    }

    /// Only the rows of a small change, each to the end of its line.
    func small(_ newest: CVPixelBuffer, at now: Double) -> CVPixelBuffer {
        last = now
        let rows = ahead.map { rows in rows.lowerBound < top && rows.upperBound <= top ? rows : line(newest, rows) }
        remember(rows, below: top)
        compose(newest, rows)
        return shown!
    }

    private func remember(_ rows: [Range<Int>], below end: Int) {
        for r in rows where r.upperBound > end && !early.contains(r) { early.append(r) }
    }

    /// How large a part became, so that the next one fits better. Half of it, as one part of a page differs from the next.
    func took(_ bytes: Int, expected: Double) {
        if expected > 0 { scale += (min(2, max(0.1, Double(bytes) / expected)) - scale) / 2 }
    }

    // MARK: Pixels

    private func read<T>(_ images: [CVPixelBuffer], _ body: ([UnsafePointer<UInt8>], [Int]) -> T) -> T {
        for i in images { CVPixelBufferLockBaseAddress(i, .readOnly) }
        defer { for i in images { CVPixelBufferUnlockBaseAddress(i, .readOnly) } }
        return body(images.map { UnsafePointer(CVPixelBufferGetBaseAddressOfPlane($0, 0)!.assumingMemoryBound(to: UInt8.self)) },
                    images.map { CVPixelBufferGetBytesPerRowOfPlane($0, 0) })
    }

    private func compare(_ old: CVPixelBuffer, _ new: CVPixelBuffer, bytes: Double) {
        let n = (height + Self.tile - 1) / Self.tile, across = width / Self.tile
        (tiles, sizes) = ([], [])
        read([old, new]) { p, stride in
            for row in 0..<n {
                let rows = row * Self.tile..<min(height - 1, (row + 1) * Self.tile) // The last row has none below.
                var steps = 0, first = across, last = 0
                for x in 0..<across {
                    // Plain loops over bytes become vector code. SIMD32 itself took a hundred times as long.
                    var differs: UInt8 = 0, sum: Int32 = 0
                    for y in rows {
                        let a = p[1] + y * stride[1] + x * Self.tile, b = a + stride[1], old = p[0] + y * stride[0] + x * Self.tile
                        for i in 0..<Self.tile {
                            let v = Int16(truncatingIfNeeded: a[i])
                            differs |= a[i] ^ old[i]
                            sum &+= Int32(min(abs(v &- Int16(truncatingIfNeeded: a[i + 1])) &+ abs(v &- Int16(truncatingIfNeeded: b[i])), 40))
                        }
                    }
                    guard differs != 0 else { continue }
                    (first, last) = (min(first, x), x + 1)
                    steps += Int(sum)
                }
                tiles.append(first < last ? first..<last : 0..<0)
                sizes.append(Double(steps) * bytes)
            }
        }
    }

    /// Whether two neighbouring rows are the same in the part of the picture that changes.
    private func same(_ p: UnsafePointer<UInt8>, _ stride: Int, _ y: Int) -> Bool {
        guard y > 0, y < height else { return true }
        let t = tiles[y / Self.tile].isEmpty ? tiles[(y - 1) / Self.tile] : tiles[y / Self.tile]
        let from = p + y * stride + t.lowerBound * Self.tile
        return memcmp(from, from - stride, t.count * Self.tile) == 0
    }

    /// Where to cut near a row of tiles: between two lines, if there is such a place, and never without anything new above it.
    /// And down to where a line of the old page would stick out below it.
    private func cut(_ newest: CVPixelBuffer, near limit: Int) -> (end: Int, clear: Int) {
        read([newest, shown!]) { p, stride in
            var end = limit
            while end > top && !same(p[0], stride[0], end) { end -= 2 }
            if (top..<max(top, end)).allSatisfy({ memcmp(p[0] + $0 * stride[0], p[1] + $0 * stride[1], width) == 0 }) {
                end = limit
                while end < min(height, limit + 64) && !same(p[0], stride[0], end) { end += 2 }
                if end >= min(height, limit + 64) { return (limit, limit) }
            }
            var clear = end
            while clear < min(height, end + 64) && !same(p[1], stride[1], clear) { clear += 2 }
            return (end, clear)
        }
    }

    /// The whole line that a change belongs to.
    private func line(_ newest: CVPixelBuffer, _ rows: Range<Int>) -> Range<Int> {
        read([newest]) { p, stride in
            var (a, b) = (rows.lowerBound & ~1, min(height, (rows.upperBound + 1) & ~1))
            while a > max(0, rows.lowerBound - 32) && !same(p[0], stride[0], a) { a -= 2 }
            while b < min(height, rows.upperBound + 32) && !same(p[0], stride[0], b) { b += 2 }
            return a..<b
        }
    }

    /// What the viewer has, with these rows of the newest capture. Down to `below`, the last of the first ones is drawn on.
    private func compose(_ newest: CVPixelBuffer, _ rows: [Range<Int>], below: Int = 0) {
        var made: CVPixelBuffer?
        guard let old = shown, let pool, CVPixelBufferPoolCreatePixelBuffer(nil, pool, &made) == kCVReturnSuccess, let made else { return }
        CVBufferPropagateAttachments(newest, made)
        for i in [old, newest] { CVPixelBufferLockBaseAddress(i, .readOnly) }
        CVPixelBufferLockBaseAddress(made, [])
        for plane in 0..<2 {
            func at(_ i: CVPixelBuffer, _ y: Int) -> UnsafeMutableRawPointer {
                CVPixelBufferGetBaseAddressOfPlane(i, plane)! + y * CVPixelBufferGetBytesPerRowOfPlane(i, plane)
            }
            for y in 0..<height >> plane { memcpy(at(made, y), at(old, y), width) }
            if let first = rows.first, below > first.upperBound {
                for y in first.upperBound >> plane..<below >> plane { memcpy(at(made, y), at(newest, (first.upperBound >> plane) - 1), width) }
            }
            for r in rows { for y in r.lowerBound >> plane..<(r.upperBound + plane) >> plane { memcpy(at(made, y), at(newest, y), width) } }
        }
        CVPixelBufferUnlockBaseAddress(made, [])
        for i in [old, newest] { CVPixelBufferUnlockBaseAddress(i, .readOnly) }
        (shown, ahead) = (made, [])
    }
}
