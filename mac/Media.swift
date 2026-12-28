import AppKit
import AVFoundation
import CoreAudio
import CryptoKit
import os
import VideoToolbox

// Convert one Annex B access unit into length-prefixed NALs. Keep parameter
// sets out of the sample and pass them to the format description instead.
struct AccessUnit {
    var sets = [Int: Data]()
    var sample = Data()

    init?(_ bytes: UnsafeBufferPointer<UInt8>) {
        var start: Int?, zeros = 0
        var picture = false
        sample.reserveCapacity(bytes.count)
        for i in 0...bytes.count {
            if i < bytes.count && bytes[i] == 0 {
                zeros += 1
                continue
            }
            defer { zeros = 0 }
            guard i == bytes.count || (bytes[i] == 1 && zeros >= 2) else {
                if start == nil { return nil }
                continue
            }
            if let start {
                let end = i - zeros
                guard end - start >= 2, bytes[start] & 128 == 0, bytes[start + 1] & 7 != 0 else { return nil }
                let type = Int(bytes[start] >> 1)
                if (32...34).contains(type) {
                    sets[type] = Data(bytes[start..<end])
                } else {
                    picture = picture || type <= 31
                    var size = UInt32(end - start).bigEndian
                    withUnsafeBytes(of: &size) { sample.append(contentsOf: $0) }
                    sample.append(bytes.baseAddress! + start, count: end - start)
                }
            }
            start = i + 1
        }
        if !picture { return nil }
    }
}

final class Decoder {
    private var sets = [Int: Data]()
    private var format: CMVideoFormatDescription?
    private var session: VTDecompressionSession?
    var dimensions: UInt32 = 0

    deinit { if let session { VTDecompressionSessionInvalidate(session) } }

    func submit(_ bytes: UnsafeBufferPointer<UInt8>, output: @escaping (CVPixelBuffer?) -> Void) throws -> Bool {
        guard dimensions != 0, let unit = AccessUnit(bytes) else { return false }
        if unit.sets.contains(where: { sets[$0.key] != $0.value }) {
            sets.merge(unit.sets) { _, new in new }
            if let session { VTDecompressionSessionInvalidate(session) }
            session = nil
        }
        if session == nil {
            guard sets.count == 3 else { return false }
            let description = try CMVideoFormatDescription(hevcParameterSets: (32...34).map { sets[$0]! })
            let size = description.dimensions
            // A phone may be turned while it's streamed.
            guard [size.width, size.height].sorted() == [Int32(dimensions >> 16), Int32(dimensions & 0xffff)].sorted() else { return false }
            format = description
            let spec = [kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder: true]
            let attrs: [CFString: Any] = [kCVPixelBufferMetalCompatibilityKey: true,
                kCVPixelBufferPixelFormatTypeKey: kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange]
            guard VTDecompressionSessionCreate(allocator: nil, formatDescription: description,
                decoderSpecification: spec as CFDictionary, imageBufferAttributes: attrs as CFDictionary,
                outputCallback: nil, decompressionSessionOut: &session) == noErr, let session else { return false }
            VTSessionSetProperty(session, key: kVTDecompressionPropertyKey_RealTime, value: kCFBooleanTrue)
        }
        let block = try CMBlockBuffer(length: unit.sample.count)
        try unit.sample.withUnsafeBytes { try block.replaceDataBytes(with: $0) }
        let sample = try CMSampleBuffer(dataBuffer: block, formatDescription: format,
            numSamples: 1, sampleTimings: [], sampleSizes: [unit.sample.count])
        return VTDecompressionSessionDecodeFrame(session!, sampleBuffer: sample,
            flags: ._EnableAsynchronousDecompression, infoFlagsOut: nil) { status, _, image, _, _ in
            output(status == noErr ? image : nil)
        } == noErr
    }
}

// Bounded to tenths of a millisecond. Keep the overflow bin explicit.
struct Timings {
    private var bins = [Int](repeating: 0, count: 1001)
    private(set) var count = 0

    mutating func record(_ seconds: Double) {
        bins[min(1000, max(0, Int((seconds * 10_000).rounded())))] += 1
        count += 1
    }

    func ms(_ percentile: Int) -> String {
        var rank = (count * percentile + 99) / 100
        guard rank > 0 else { return "-" }
        for (i, samples) in bins.enumerated() {
            rank -= samples
            if rank <= 0 { return i == 1000 ? "100+" : String(Double(i) / 10) }
        }
        return "-"
    }

    var percentiles: String { "\(ms(50))/\(ms(95))/\(ms(99))" }
}

struct VideoStats {
    var start: Double?
    var received = 0, lastID = 0, failed = 0, submitted = 0, skipped = 0, rested = 0
    var decode = Timings(), toScreen = Timings(), interval = Timings(), active = Timings(), jitter = Timings()
    private var previous: Double?
    private(set) var path = 0.0, measured = 0.0
    private(set) var late = 0, gaps = 0, reordered = 0

    // macOS shows the first picture after a rest, but gives no time for it.
    mutating func presented(_ time: Double, receivedAt: Double, held: Double = 0, rested: Bool = false) {
        guard time > 0 else {
            if rested { self.rested += 1 } else { skipped += 1 }
            return
        }
        toScreen.record(time - receivedAt)
        if time - receivedAt > 1.0 / 60 { late += 1 }
        if let previous {
            let delta = time - previous
            guard delta >= 0 else { reordered += 1; return }
            interval.record(delta)
            // Damage-driven video stops on a static desktop. Count long gaps separately.
            if delta < 0.1 {
                active.record(delta)
                jitter.record(abs(delta - 1.0 / 60))
            } else { gaps += 1 }
        }
        let sample = time - receivedAt - held
        path = time - measured < 0.15 ? 0.9 * path + 0.1 * sample : sample
        measured = time
        previous = time
    }

    func summary(at end: Double) -> String? {
        guard let start, end > start else { return nil }
        func fps(_ n: Int) -> String { String(format: "%.2f", Double(n) / (end - start)) }
        return "seconds=\(Int(end - start)) received=\(received) rx_fps=\(fps(received)) seq_gaps=\(lastID - received) " +
            "presented=\(toScreen.count) presented_fps=\(fps(toScreen.count)) late_60hz=\(late) gaps_100ms=\(gaps) " +
            "decode_failed=\(failed) decode_pending=\(received - failed - decode.count) unsubmitted=\(decode.count - submitted) " +
            "metal_skipped=\(skipped) after_rest=\(rested) metal_pending=\(submitted - skipped - rested - toScreen.count) " +
            "reordered=\(reordered) " +
            "ms_p50/p95/p99 decode=\(decode.percentiles) rx_to_screen=\(toScreen.percentiles) " +
            "interval=\(interval.percentiles) interval_lt100=\(active.percentiles) jitter_lt100_p95=\(jitter.ms(95))"
    }
}

struct VideoFrame {
    let buffer: CVPixelBuffer
    let receivedAt: Double
    let stats: OSAllocatedUnfairLock<VideoStats>
    var size: NSSize { NSSize(width: CVPixelBufferGetWidth(buffer), height: CVPixelBufferGetHeight(buffer)) }
}

func fitted(_ size: CGSize, in bounds: CGRect) -> CGRect {
    let scale = min(bounds.width / size.width, bounds.height / size.height)
    let w = size.width * scale, h = size.height * scale
    return CGRect(x: bounds.midX - w / 2, y: bounds.midY - h / 2, width: w, height: h)
}

/// Draws decoded pictures with the screen's own values, as the hosts send them. Their streams claim BT.709's curve.
final class Painter {
    let queue: MTLCommandQueue
    private var pipeline: MTLRenderPipelineState?
    // The first time on a Mac this takes half a second. A picture that comes sooner waits for it.
    private let compiler = DispatchQueue(label: "org.lumen.shader", qos: .userInteractive)
    private static let shader = """
        #include <metal_stdlib>
        using namespace metal;
        vertex float4 corner(uint i [[vertex_id]]) { // One triangle covers the picture.
            return float4(i == 1 ? 3 : -1, i == 2 ? 3 : -1, 0, 1);
        }
        fragment float4 paint(float4 at [[position]], texture2d<float> luma [[texture(0)]],
                              texture2d<float> chroma [[texture(1)]]) {
            // Colour sits on the left one of two columns, midway between two rows.
            constexpr sampler smooth(coord::pixel, filter::linear);
            float2 c = (chroma.sample(smooth, (at.xy + float2(0.5, 0)) / 2).rg * 255 - 128) / 224;
            float y = (luma.read(uint2(at.xy)).r * 255 - 16) / 219;
            return float4(y + 1.5748 * c.y, y - 0.187324 * c.x - 0.468124 * c.y, y + 1.8556 * c.x, 1);
        }
        """

    init?() {
        guard let device = MTLCreateSystemDefaultDevice(), let queue = device.makeCommandQueue() else { return nil }
        self.queue = queue
        compiler.async { [self] in
            guard let library = try? device.makeLibrary(source: Self.shader, options: nil) else { return }
            let descriptor = MTLRenderPipelineDescriptor()
            descriptor.vertexFunction = library.makeFunction(name: "corner")
            descriptor.fragmentFunction = library.makeFunction(name: "paint")
            descriptor.colorAttachments[0].pixelFormat = .bgra8Unorm
            pipeline = try? device.makeRenderPipelineState(descriptor: descriptor)
        }
    }

    func paint(_ picture: CVPixelBuffer, on target: MTLTexture, _ command: MTLCommandBuffer) -> Bool {
        let pass = MTLRenderPassDescriptor()
        pass.colorAttachments[0].texture = target
        pass.colorAttachments[0].loadAction = .dontCare
        guard let pipeline = compiler.sync(execute: { pipeline }),
              let surface = CVPixelBufferGetIOSurface(picture)?.takeUnretainedValue(),
              let encoder = command.makeRenderCommandEncoder(descriptor: pass) else { return false }
        encoder.setRenderPipelineState(pipeline)
        for plane in 0..<2 {
            let shape = MTLTextureDescriptor.texture2DDescriptor(pixelFormat: plane == 0 ? .r8Unorm : .rg8Unorm,
                width: CVPixelBufferGetWidthOfPlane(picture, plane), height: CVPixelBufferGetHeightOfPlane(picture, plane),
                mipmapped: false)
            encoder.setFragmentTexture(queue.device.makeTexture(descriptor: shape, iosurface: surface, plane: plane), index: plane)
        }
        encoder.drawPrimitives(type: .triangle, vertexStart: 0, vertexCount: 3)
        encoder.endEncoding()
        // The decoder must not reuse its picture before it has been read.
        command.addCompletedHandler { _ in withExtendedLifetime(picture) {} }
        return true
    }
}

final class Cursors {
    private let cache = NSCache<NSData, NSCursor>()
    init() { cache.countLimit = 64 }

    private var currentScale: CGFloat = 1
    func shape(_ data: Data, scale: CGFloat = 1) -> NSCursor {
        guard scale > 0, data.count >= 8 else { return .arrow }
        func field(_ i: Int) -> Int { Int(data[i]) << 8 | Int(data[i + 1]) }
        let w = field(0), h = field(2), x = field(4), y = field(6)
        guard (1...256).contains(w), (1...256).contains(h), x < w, y < h,
              data.count == 8 + w * h * 4 else { return .arrow }
        if scale != currentScale {
            cache.removeAllObjects()
            currentScale = scale
        }
        let key = Data(SHA256.hash(data: data)) as NSData
        if let cached = cache.object(forKey: key) { return cached }
        guard let source = CGDataProvider(data: data.dropFirst(8) as CFData),
              let image = CGImage(width: w, height: h, bitsPerComponent: 8, bitsPerPixel: 32,
                                  bytesPerRow: 4 * w, space: CGColorSpaceCreateDeviceRGB(),
                                  bitmapInfo: CGBitmapInfo(rawValue: CGImageAlphaInfo.premultipliedLast.rawValue),
                                  provider: source, decode: nil, shouldInterpolate: false, intent: .defaultIntent)
        else { return .arrow }
        let cursor = NSCursor(image: NSImage(cgImage: image, size: NSSize(width: CGFloat(w) * scale, height: CGFloat(h) * scale)),
                              hotSpot: NSPoint(x: CGFloat(x) * scale, y: CGFloat(y) * scale))
        cache.setObject(cursor, forKey: key)
        return cursor
    }
}

struct Watching<Picture> {
    private var frames: [(Double, Picture)] = []
    var count: Int { frames.count }
    private(set) var latest: Picture?
    private(set) var delay = 0.0
    private var ticked = 0.0, arrived = 0.0
    /// The last picture, the time between two of them, smoothed, and when that was last too long for a film.
    private var came = 0.0, pace = 0.5, slow = 0.0
    var activity = CACurrentMediaTime()
    /// When the oldest picture is due.
    var next: Double? { frames.first.map { $0.0 + delay } }

    mutating func reset() { (frames, latest) = ([], nil) }

    /// After a still scene the film goes on with its last delay, so that it doesn't run ahead of the sound. Not after an input.
    mutating func begin(target: Double) { delay = activity < ticked ? min(delay, target) : 0 }

    /// Whether a film plays, asked for each picture. Letters and a blinking caret come too slowly. A single gap, however
    /// long, ends nothing.
    mutating func plays(_ now: Double) -> Bool {
        pace += (min(0.4, now - came) - pace) / 10
        came = now
        if pace > 0.08 { slow = now }
        return now - slow >= 1
    }

    static func target(now: Double, activity: Double, playout: Double, device: Double,
                       path: Double, measured: Double) -> Double? {
        guard now - activity >= 3 else { return nil }
        guard (0...0.15).contains(now - measured),
              playout > 0, playout <= 0.3, device > 0, device <= 0.5,
              path > 0, path <= 0.1 else { return 0 }
        return min(0.3, max(0, playout + device - path))
    }

    mutating func append(_ picture: Picture, at now: Double) {
        if latest == nil { ticked = now }
        arrived = now
        latest = picture
        if count == 20 { frames.removeLast() }
        frames.append((now, picture))
    }

    mutating func due(at now: Double, target: Double) -> (Double, Picture)? {
        let step = min(0.05, max(0, now - ticked)) * 0.02
        ticked = now
        if now - arrived < 0.1 { delay += min(step, max(-step, target - delay)) }
        guard let i = frames.lastIndex(where: { $0.0 <= now - delay }) else { return nil }
        let frame = frames[i]
        frames.removeFirst(i + 1)
        return (now - frame.0, frame.1)
    }
}

final class Screen: NSView {
    private var video = CAMetalLayer()
    private let painter = Painter()
    private let colorSpace = CGColorSpace(name: CGColorSpace.sRGB)!
    private let cursors = Cursors()
    private var cursor = Data()
    var input: Input?
    var timing: (() -> (Double, Double))?
    var pending: (() -> VideoFrame?)?
    var restore: ((VideoFrame) -> Void)?
    private var history = Watching<VideoFrame>()
    /// While a film plays: when the next picture has waited long enough for the sound. A display link would be simpler, but
    /// ticks unevenly for a layer that doesn't wait for the refresh, and one that does shows an answer 20 ms later.
    private var timer: DispatchSourceTimer?
    private let pressure = DispatchSource.makeMemoryPressureSource(eventMask: [.warning, .critical, .normal], queue: .main)
    private var constrained = false, published = -1.0
    // The last picture drawn, and when.
    private var last: VideoFrame?, drawn = 0.0
    private static let rest = 0.7
    private var composing = ""

    @discardableResult
    func resetWatching() -> VideoFrame? {
        guard let timer else { return nil }
        timer.cancel()
        self.timer = nil
        let latest = history.latest
        history.reset()
        if let next = pending?(), next.receivedAt > (latest?.receivedAt ?? 0) { return next }
        return latest
    }

    func interact<T>(input: Bool = false, _ forward: () -> T) -> T {
        if input { history.activity = CACurrentMediaTime() }
        let retained = history
        let newest = resetWatching()
        let result = forward()
        withExtendedLifetime(retained) {} // Release the decoder surfaces only after dispatch.
        if let newest { restore?(newest) }
        if CACurrentMediaTime() - drawn > Self.rest { stayAwake() }
        return result
    }

    /// A second without a new picture puts the layer to sleep, and macOS shows the next one 15 ms later or more. So the
    /// last one is shown again and again until a minute after the last input. Then an answer never has to wait for that.
    private func stayAwake() {
        guard timer == nil, pending?() == nil, window?.occlusionState.contains(.visible) == true,
              let last, let (command, drawable) = draw(last) else { return }
        command.present(drawable)
        command.commit()
    }

    private func target(_ frame: VideoFrame, _ now: Double) -> Double? {
        guard now - history.activity >= 3, !constrained, window?.isKeyWindow == true, NSApp.isActive,
              window?.occlusionState.contains(.visible) == true else { return nil }
        guard let (playout, device) = timing?() else { return 0 }
        let (path, measured) = frame.stats.withLock { ($0.path, $0.measured) }
        // A presentation can land between the tick and the stats snapshot.
        return Watching<VideoFrame>.target(now: CACurrentMediaTime(), activity: history.activity, playout: playout,
                                           device: device, path: path, measured: measured)
    }

    func display(_ frame: VideoFrame) -> Bool {
        let now = CACurrentMediaTime(), plays = history.plays(now)
        if timer == nil {
            guard plays, let goal = target(frame, now), goal > 0 else { return drawFrame(frame) }
            history.begin(target: goal)
            timer = DispatchSource.makeTimerSource(flags: .strict, queue: .main)
            timer?.setEventHandler { [weak self] in self?.tick() }
            timer?.resume()
        } else if !plays {
            resetWatching()
            return drawFrame(frame)
        }
        history.append(frame, at: now)
        if history.count == 1 { wait() }
        return true
    }

    private func wait() {
        guard let next = history.next else { return }
        timer?.schedule(deadline: .now() + max(0, next - CACurrentMediaTime()), leeway: .nanoseconds(0))
    }

    private func tick() {
        guard timer != nil, let newest = history.latest else { return }
        let now = CACurrentMediaTime()
        // A zero goal goes on while timing is unavailable.
        guard let goal = target(newest, now) else { return interact {} }
        if let (held, frame) = history.due(at: now, target: goal), !drawFrame(frame, held: held) { return interact {} }
        wait()
    }

    func setCursor(_ data: Data) {
        cursor = data
        window?.invalidateCursorRects(for: self)
    }

    override func resetCursorRects() {
        guard video.drawableSize.width > 0 else { return }
        let scale = video.frame.width / video.drawableSize.width
        addCursorRect(video.frame, cursor: cursors.shape(cursor, scale: scale))
    }

    override var acceptsFirstResponder: Bool { true }

    /// A desktop gets keys, as ever. Only for a phone does AppKit look for text here.
    var writes = false
    override var inputContext: NSTextInputContext? { writes ? super.inputContext : nil }
    private var pressed: NSEvent?

    /// For a phone AppKit turns keys into characters, with dead keys and input methods.
    func press(_ event: NSEvent, compose: ((NSEvent) -> Void)? = nil) -> Bool {
        guard let input else { return false }
        if event.type == .keyDown, input.writes(event.keyCode, event.modifierFlags, composing: hasMarkedText()) {
            pressed = event
            if let compose { compose(event) } else { interpretKeyEvents([event]) }
            pressed = nil
            return true
        }
        return input.key(event.type, event.keyCode, event.modifierFlags,
                         repeatKey: event.type == .keyDown && event.isARepeat)
    }

    /// A key AppKit has no use for, such as Return after an accent, is the phone's.
    override func doCommand(by selector: Selector) {
        guard let event = pressed else { return }
        pressed = nil
        _ = input?.key(.keyDown, event.keyCode, event.modifierFlags, repeatKey: event.isARepeat)
    }

    private func pointer(_ event: NSEvent) {
        guard let input, window?.isKeyWindow == true, NSApp.isActive else { return }
        let scroll = event.type == .scrollWheel
        let exit = event.type == .mouseExited
        if exit && NSEvent.pressedMouseButtons != 0 { return }
        interact(input: true) { input.mouse(event.type, button: scroll || exit ? 0 : event.buttonNumber,
            at: convert(event.locationInWindow, from: nil), in: video.frame,
            scroll: scroll ? CGSize(width: event.scrollingDeltaX, height: event.scrollingDeltaY) : .zero,
            precise: scroll && event.hasPreciseScrollingDeltas, flags: event.modifierFlags) }
    }

    override func mouseMoved(with event: NSEvent) { pointer(event) }
    override func mouseExited(with event: NSEvent) { pointer(event) }
    override func mouseDown(with event: NSEvent) { pointer(event) }
    override func rightMouseDown(with event: NSEvent) { pointer(event) }
    override func otherMouseDown(with event: NSEvent) { pointer(event) }
    override func mouseUp(with event: NSEvent) { pointer(event) }
    override func rightMouseUp(with event: NSEvent) { pointer(event) }
    override func otherMouseUp(with event: NSEvent) { pointer(event) }
    override func mouseDragged(with event: NSEvent) { pointer(event) }
    override func rightMouseDragged(with event: NSEvent) { pointer(event) }
    override func otherMouseDragged(with event: NSEvent) { pointer(event) }
    override func scrollWheel(with event: NSEvent) { pointer(event) }

    override init(frame: CGRect) {
        super.init(frame: frame)
        addTrackingArea(NSTrackingArea(rect: .zero, options: [.mouseEnteredAndExited, .activeInKeyWindow, .inVisibleRect],
                                       owner: self, userInfo: nil))
        pressure.setEventHandler { [weak self] in
            guard let self else { return }
            constrained = !pressure.data.contains(.normal)
            if constrained { interact {} }
        }
        pressure.resume()
        wantsLayer = true
        layer?.backgroundColor = NSColor.black.cgColor
        clearVideo()
    }

    func clearVideo() {
        (published, last) = (-1, nil)
        video.removeFromSuperlayer()
        video = CAMetalLayer()
        video.device = painter?.queue.device
        video.displaySyncEnabled = false
        video.colorspace = colorSpace
        layer?.insertSublayer(video, at: 0)
    }

    required init?(coder: NSCoder) { fatalError() }

    override func layout() {
        super.layout()
        if video.drawableSize.width > 0 {
            CATransaction.begin()
            CATransaction.setDisableActions(true)
            video.frame = fitted(video.drawableSize, in: bounds)
            window?.invalidateCursorRects(for: self)
            CATransaction.commit()
        }
    }

    private func draw(_ frame: VideoFrame) -> (MTLCommandBuffer, CAMetalDrawable)? {
        guard let command = painter?.queue.makeCommandBuffer(), let drawable = video.nextDrawable(),
              painter?.paint(frame.buffer, on: drawable.texture, command) == true else { return nil }
        (last, drawn) = (frame, CACurrentMediaTime())
        DispatchQueue.main.asyncAfter(deadline: .now() + Self.rest) { [weak self, drawn] in
            guard let self, self.drawn == drawn else { return }
            if let newest = resetWatching() { restore?(newest) } // The film stands still or is over.
            if self.drawn == drawn, drawn - history.activity < 60 { stayAwake() }
        }
        return (command, drawable)
    }

    func drawFrame(_ frame: VideoFrame, held: Double = 0) -> Bool {
        if frame.receivedAt == published { return true }
        let size = CGSize(width: CVPixelBufferGetWidth(frame.buffer), height: CVPixelBufferGetHeight(frame.buffer))
        if video.drawableSize != size {
            video.drawableSize = size
            needsLayout = true
            layoutSubtreeIfNeeded()
        }
        let rested = CACurrentMediaTime() - drawn > Self.rest
        guard let (command, drawable) = draw(frame) else { return false }
        frame.stats.withLock { $0.submitted += 1 }
        published = frame.receivedAt
        drawable.addPresentedHandler { [stats = frame.stats, receivedAt = frame.receivedAt] drawable in
            stats.withLock { $0.presented(drawable.presentedTime, receivedAt: receivedAt, held: held, rested: rested) }
        }
        command.present(drawable)
        command.commit()
        return true
    }
}

/// AppKit composes the characters for a phone here, dead keys included.
extension Screen: NSTextInputClient {
    private func plain(_ text: Any) -> String { (text as? NSAttributedString)?.string ?? text as? String ?? "" }
    func insertText(_ string: Any, replacementRange: NSRange) {
        composing = ""
        input?.type(plain(string))
    }
    func setMarkedText(_ string: Any, selectedRange: NSRange, replacementRange: NSRange) { composing = plain(string) }
    func unmarkText() { composing = "" }
    func hasMarkedText() -> Bool { !composing.isEmpty }
    func markedRange() -> NSRange { NSRange(location: composing.isEmpty ? NSNotFound : 0, length: composing.utf16.count) }
    func selectedRange() -> NSRange { NSRange(location: 0, length: 0) }
    func validAttributesForMarkedText() -> [NSAttributedString.Key] { [] }
    func attributedSubstring(forProposedRange range: NSRange, actualRange: NSRangePointer?) -> NSAttributedString? { nil }
    func characterIndex(for point: NSPoint) -> Int { NSNotFound }
    func firstRect(forCharacterRange range: NSRange, actualRange: NSRangePointer?) -> NSRect {
        window?.convertToScreen(convert(bounds, to: nil)) ?? .zero
    }
}

// The output device pulls audio on its own thread; the session's jitter buffer fills it.
final class Audio {
    typealias Render = (UInt32, UnsafeMutablePointer<Float>, UnsafeMutablePointer<Float>) -> Void
    let engine = AVAudioEngine()
    static let format = AVAudioFormat(standardFormatWithSampleRate: 48_000, channels: 2)!
    private var observer: NSObjectProtocol?
    var routeChanged: (() -> Void)?
    private var latency = 0.0, sampled = 0.0

    var deviceDelay: Double {
        let now = CACurrentMediaTime()
        // Asking macOS holds up the main thread for 3 ms. A change of the output resets `sampled`.
        if now - sampled > (latency > 0 ? 5 : 0.25) {
            // AVAudioIONode reports the device and stream latency together in seconds.
            latency = engine.isRunning ? engine.outputNode.presentationLatency : 0
            sampled = now
        }
        return latency
    }

    init(_ render: @escaping Render) {
        let source = AVAudioSourceNode(format: Self.format) { _, _, frames, list in
            let buffers = UnsafeMutableAudioBufferListPointer(list)
            if buffers.count == 2, let left = buffers[0].mData, let right = buffers[1].mData {
                render(frames, left.assumingMemoryBound(to: Float.self), right.assumingMemoryBound(to: Float.self))
            }
            return noErr
        }
        engine.attach(source)
        engine.connect(source, to: engine.mainMixerNode, format: Self.format)
    }

    func start(onFailure: @escaping () -> Void) throws {
        // A device change stops the engine. Leave the audio thread before restarting it.
        observer = NotificationCenter.default.addObserver(forName: .AVAudioEngineConfigurationChange,
                                                          object: engine, queue: nil) { [weak self] _ in
            DispatchQueue.main.async {
                self?.sampled = 0
                self?.routeChanged?()
                self?.restart(attempts: 5, onFailure)
            }
        }
        do { try begin() } catch { stop(); throw error }
    }

    // The playout delay includes one output block, and Core Audio holds another. A new device has its own size.
    private func begin() throws {
        var frames: UInt32 = 256
        if let unit = engine.outputNode.audioUnit {
            AudioUnitSetProperty(unit, kAudioDevicePropertyBufferFrameSize, kAudioUnitScope_Global, 0,
                                 &frames, UInt32(MemoryLayout<UInt32>.size))
        }
        try engine.start()
    }

    // A new device can refuse to start for a moment: retry for about two seconds, until stopped.
    private func restart(attempts: Int, _ onFailure: @escaping () -> Void) {
        guard observer != nil, !engine.isRunning else { return }
        do { try begin() } catch {
            guard attempts > 1 else { return onFailure() }
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.5) { [weak self] in
                self?.restart(attempts: attempts - 1, onFailure)
            }
        }
    }

    // Returns after the last render call.
    func stop() {
        if let observer { NotificationCenter.default.removeObserver(observer) }
        observer = nil
        engine.stop()
    }
}
