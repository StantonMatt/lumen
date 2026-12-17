import AppKit
import AVFoundation
import CoreImage
import CryptoKit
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
            guard size.width == dimensions >> 16, size.height == dimensions & 0xffff else { return false }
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

func fitted(_ size: CGSize, in bounds: CGRect) -> CGRect {
    let scale = min(bounds.width / size.width, bounds.height / size.height)
    let w = size.width * scale, h = size.height * scale
    return CGRect(x: bounds.midX - w / 2, y: bounds.midY - h / 2, width: w, height: h)
}

// Metal's texture origin is the upper left, Core Image's is the lower left.
func metalImage(_ buffer: CVPixelBuffer) -> CIImage {
    CIImage(cvPixelBuffer: buffer).oriented(.downMirrored)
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

final class Screen: NSView {
    private var video = CAMetalLayer()
    private var context: CIContext?
    private var queue: MTLCommandQueue?
    private let colorSpace = CGColorSpace(name: CGColorSpace.sRGB)!
    private let cursors = Cursors()
    private var cursor = Data()
    var input: Input?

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

    private func pointer(_ event: NSEvent) {
        guard let input, window?.isKeyWindow == true, NSApp.isActive else { return }
        let scroll = event.type == .scrollWheel
        input.mouse(event.type, button: scroll ? 0 : event.buttonNumber,
            at: convert(event.locationInWindow, from: nil), in: video.frame,
            scroll: scroll ? CGSize(width: event.scrollingDeltaX, height: event.scrollingDeltaY) : .zero,
            precise: scroll && event.hasPreciseScrollingDeltas, flags: event.modifierFlags)
    }

    override func mouseMoved(with event: NSEvent) { pointer(event) }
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
        wantsLayer = true
        layer?.backgroundColor = NSColor.black.cgColor
        guard let device = MTLCreateSystemDefaultDevice(), let queue = device.makeCommandQueue() else { return }
        self.queue = queue
        context = CIContext(mtlCommandQueue: queue, options: [.cacheIntermediates: false])
        clearVideo()
    }

    func clearVideo() {
        video.removeFromSuperlayer()
        video = CAMetalLayer()
        video.device = queue?.device
        video.framebufferOnly = false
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

    func drawFrame(_ buffer: CVPixelBuffer) -> Bool {
        let image = metalImage(buffer)
        if video.drawableSize != image.extent.size {
            video.drawableSize = image.extent.size
            needsLayout = true
            layoutSubtreeIfNeeded()
        }
        guard let context, let command = queue?.makeCommandBuffer(), let drawable = video.nextDrawable() else {
            return false
        }
        context.render(image, to: drawable.texture, commandBuffer: command, bounds: image.extent, colorSpace: colorSpace)
        command.present(drawable)
        command.commit()
        return true
    }
}

final class Audio {
    private let engine = AVAudioEngine()
    private let player = AVAudioPlayerNode()
    static let format = AVAudioFormat(standardFormatWithSampleRate: 48_000, channels: 2)!
    private var queued = 0

    init() {
        engine.attach(player)
        engine.connect(player, to: engine.mainMixerNode, format: Self.format)
    }

    static func pcm(_ bytes: Data) -> AVAudioPCMBuffer? {
        guard !bytes.isEmpty, bytes.count % 4 == 0,
              let buffer = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: UInt32(bytes.count / 4)),
              let channels = buffer.floatChannelData else { return nil }
        buffer.frameLength = buffer.frameCapacity
        bytes.withUnsafeBytes { raw in
            for i in 0..<Int(buffer.frameLength) {
                channels[0][i] = Float(raw.loadUnaligned(fromByteOffset: i * 4, as: Int16.self)) / 32768
                channels[1][i] = Float(raw.loadUnaligned(fromByteOffset: i * 4 + 2, as: Int16.self)) / 32768
            }
        }
        return buffer
    }

    func play(_ bytes: Data) throws {
        guard queued < 2880, let buffer = Self.pcm(bytes) else { return } // Bound playout to ~60 ms.
        if !engine.isRunning { try engine.start() }
        let count = Int(buffer.frameLength)
        queued += count
        player.scheduleBuffer(buffer, completionCallbackType: .dataRendered) { [weak self] _ in
            DispatchQueue.main.async { self?.queued -= count }
        }
        if !player.isPlaying { player.play() }
    }

    func stop() {
        player.stop()
        engine.stop()
    }
}
