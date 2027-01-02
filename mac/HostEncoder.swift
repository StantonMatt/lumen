import CoreAudio
import Foundation
import VideoToolbox

// ScreenCaptureKit may provide either interleaved stereo or one plane per channel.
func sendStereo(_ buffers: UnsafeMutableAudioBufferListPointer, frames n: Int,
                send: (UnsafePointer<Float>) -> Void) throws {
    if buffers.count == 1, buffers[0].mNumberChannels == 2, buffers[0].mDataByteSize == n * 8,
       let data = buffers[0].mData {
        send(data.assumingMemoryBound(to: Float.self))
    } else if buffers.count == 2, buffers.allSatisfy({ $0.mNumberChannels == 1 && $0.mDataByteSize == n * 4 }),
              let l = buffers[0].mData, let r = buffers[1].mData {
        let left = l.assumingMemoryBound(to: Float.self), right = r.assumingMemoryBound(to: Float.self)
        var pcm = [Float](repeating: 0, count: n * 2)
        for i in 0..<n { pcm[2*i] = left[i]; pcm[2*i+1] = right[i] }
        send(pcm)
    } else { throw CocoaError(.fileReadCorruptFile) }
}

final class HostEncoder {
    let session: VTCompressionSession, repairs: Bool
    private var bitrate: Int, finest = 1
    /// `shown` is the viewer's own size, as from `lumen_video_size`. It counts only at the start, when the window may
    /// still grow, so never less than 1920. More than 2226 takes too long to encode.
    static func size(_ width: Int, _ height: Int, shown: UInt32 = 0) -> (Int, Int) {
        let long = Double(max(width, height))
        let wish = long * min(Double(shown >> 16) / Double(width), Double(shown & 0xffff) / Double(height))
        let scale = min(1, min(2226, max(1920, wish)) / long)
        func even(_ n: Int) -> Int { 2 * max(1, Int((Double(n) * scale / 2).rounded())) }
        return (even(width), even(height))
    }

    func update(_ rate: Int) throws {
        guard rate != bitrate else { return }
        try Self.check(VTSessionSetProperty(session, key: kVTCompressionPropertyKey_AverageBitRate, value: NSNumber(value: rate)))
        bitrate = rate
    }

    /// The finest quantizer it may use. An encoder that can't be told goes on without a limit.
    func limit(_ quantizer: Int) {
        guard quantizer != finest else { return }
        VTSessionSetProperty(session, key: kVTCompressionPropertyKey_MinAllowedFrameQP, value: NSNumber(value: quantizer))
        finest = quantizer
    }

    /// With `repairs`, it keeps pictures for small repairs and gives them tokens. Any picture may name several older ones then, so
    /// only for a viewer whose decoder has been tried with that. Told later, it would send pictures that no viewer can use after a
    /// loss. An encoder that can't do it goes on without.
    init(width: Int, height: Int, bitrate: Int, lowLatency: Bool, perSecond: Int = 60, repairs: Bool = false) throws {
        (self.bitrate, self.repairs) = (bitrate, repairs)
        var encoder: VTCompressionSession?
        let spec = [kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder: true,
                    kVTVideoEncoderSpecification_EnableLowLatencyRateControl: lowLatency]
        let attrs: [CFString: Any] = [kCVPixelBufferPixelFormatTypeKey: kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                                     kCVPixelBufferIOSurfacePropertiesKey: [:] as [String: Any]]
        try Self.check(VTCompressionSessionCreate(allocator: nil, width: Int32(width), height: Int32(height),
            codecType: kCMVideoCodecType_HEVC, encoderSpecification: spec as CFDictionary,
            imageBufferAttributes: attrs as CFDictionary, compressedDataAllocator: nil, outputCallback: nil,
            refcon: nil, compressionSessionOut: &encoder))
        session = encoder!
        let properties: [CFString: Any] = [kVTCompressionPropertyKey_RealTime: true,
            kVTCompressionPropertyKey_ProfileLevel: kVTProfileLevel_HEVC_Main_AutoLevel,
            kVTCompressionPropertyKey_AllowFrameReordering: false, kVTCompressionPropertyKey_ExpectedFrameRate: perSecond,
            kVTCompressionPropertyKey_AverageBitRate: bitrate]
        try Self.check(VTSessionSetProperties(session, propertyDictionary: properties as CFDictionary))
        if repairs { VTSessionSetProperty(session, key: kVTCompressionPropertyKey_EnableLTR, value: kCFBooleanTrue) }
        try Self.check(VTCompressionSessionPrepareToEncodeFrames(session))
    }

    deinit { VTCompressionSessionInvalidate(session) }

    static func check(_ status: OSStatus) throws {
        if status != noErr { throw NSError(domain: NSOSStatusErrorDomain, code: Int(status)) }
    }

    /// `shown` is the token of a picture that the viewer has. A `repair` builds on the last one of those.
    func encode(_ image: CVPixelBuffer, at pts: CMTime, key: Bool, repair: Bool = false, shown: Int? = nil,
                output: @escaping @Sendable (OSStatus, CMSampleBuffer?) -> Void) throws {
        var props = [CFString: Any]()
        if key { props[kVTEncodeFrameOptionKey_ForceKeyFrame] = true }
        if repair { props[kVTEncodeFrameOptionKey_ForceLTRRefresh] = true }
        if let shown { props[kVTEncodeFrameOptionKey_AcknowledgedLTRTokens] = [shown] } // With several it takes an older one.
        try Self.check(VTCompressionSessionEncodeFrame(session, imageBuffer: image, presentationTimeStamp: pts,
            duration: .invalid, frameProperties: props.isEmpty ? nil : props as CFDictionary, infoFlagsOut: nil) { status, _, frame in
                output(status, frame)
            })
    }

    // VideoToolbox emits length-prefixed NALs. Each sync picture must carry its own parameter sets.
    static func picture(_ frame: CMSampleBuffer) -> (data: Data, key: Bool, head: Head?, token: Int?)? {
        guard let block = frame.dataBuffer, let format = frame.formatDescription else { return nil }
        let attrs = CMSampleBufferGetSampleAttachmentsArray(frame, createIfNecessary: false) as? [[CFString: Any]]
        let sync = attrs?.first?[kCMSampleAttachmentKey_NotSync] as? Bool != true
        let token = attrs?.first?[kVTSampleAttachmentKey_RequireLTRAcknowledgementToken] as? Int
        var bytes = Data()
        if sync {
            for i in 0..<3 {
                var p: UnsafePointer<UInt8>?, length = 0, header: Int32 = 0
                guard CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(format, parameterSetIndex: i,
                    parameterSetPointerOut: &p, parameterSetSizeOut: &length, parameterSetCountOut: nil,
                    nalUnitHeaderLengthOut: &header) == noErr, header == 4, let p else { return nil }
                bytes.append(contentsOf: [0, 0, 0, 1])
                bytes.append(p, count: length)
            }
        }
        let start = bytes.count, count = CMBlockBufferGetDataLength(block)
        guard count >= 6 else { return nil }
        bytes.count += count
        var head: Head?
        let valid = bytes.withUnsafeMutableBytes { (raw: UnsafeMutableRawBufferPointer) in
            guard CMBlockBufferCopyDataBytes(block, atOffset: 0, dataLength: count,
                destination: raw.baseAddress! + start) == noErr else { return false }
            var offset = start
            while offset + 4 <= raw.count {
                let n = Int(raw.loadUnaligned(fromByteOffset: offset, as: UInt32.self).bigEndian)
                guard n >= 2, n <= raw.count - offset - 4 else { return false }
                raw.storeBytes(of: UInt32(1).bigEndian, toByteOffset: offset, as: UInt32.self)
                head = head ?? Self.head(Array(raw[(offset + 4)..<(offset + 4 + min(n, 24))]))
                offset += n + 4
            }
            return offset == raw.count
        }
        return valid ? (bytes, sync, head, token) : nil
    }

    /// The picture's number, modulo 2048, how many before it the one is that it builds on (0 for a key picture), and how finely
    /// it's drawn.
    struct Head: Equatable { let number: Int, back: Int, quantizer: Int }

    /// The start of a slice as VideoToolbox writes it, with 11 bits for the picture's number and 4 for its references. There is
    /// no other way to learn any of it. `nil` for anything else.
    static func head(_ slice: [UInt8]) -> Head? {
        var at = 16
        func bits(_ n: Int) -> Int {
            var value = 0
            for _ in 0..<n {
                let byte = at / 8 < slice.count ? slice[at / 8] : 0
                value = value << 1 | Int(byte >> (7 - at % 8) & 1)
                at += 1
            }
            return value
        }
        func number() -> Int { // Exp-Golomb.
            var zeros = 0
            while zeros < 16 && bits(1) == 0 { zeros += 1 }
            return 1 << zeros - 1 + bits(zeros)
        }
        guard slice.count > 8 else { return nil }
        let kind = slice[0] >> 1 & 63, key = kind == 19 || kind == 20
        guard key || kind == 1, bits(1) == 1, !key || bits(1) == 0, number() == 0, number() == (key ? 2 : 1) else { return nil }
        var id = 0, back = 0
        if !key {
            id = bits(11)
            // Its references: a set of the usual ones, of which it builds on the picture right before it, or a list.
            if bits(1) == 1 { (_, back) = (bits(4), 1) } else {
                guard bits(1) == 0 else { return nil }
                let count = number()
                guard count < 17, number() == 0 else { return nil }
                var far = 0
                for _ in 0..<count {
                    far += number() + 1
                    if bits(1) == 1 && back == 0 { back = far }
                }
                guard back > 0 else { return nil }
            }
            _ = bits(1)
        }
        guard bits(2) == 3, key || bits(1) == 0 && number() < 5 else { return nil }
        let k = number(), quantizer = 26 + (k % 2 == 0 ? -k / 2 : k / 2 + 1)
        return (1...51).contains(quantizer) ? Head(number: id, back: back, quantizer: quantizer) : nil
    }
}
