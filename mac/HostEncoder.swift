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
    let session: VTCompressionSession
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

    init(width: Int, height: Int, bitrate: Int, lowLatency: Bool, perSecond: Int = 60) throws {
        self.bitrate = bitrate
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
        try Self.check(VTCompressionSessionPrepareToEncodeFrames(session))
    }

    deinit { VTCompressionSessionInvalidate(session) }

    static func check(_ status: OSStatus) throws {
        if status != noErr { throw NSError(domain: NSOSStatusErrorDomain, code: Int(status)) }
    }

    func encode(_ image: CVPixelBuffer, at pts: CMTime, key: Bool,
                output: @escaping @Sendable (OSStatus, CMSampleBuffer?) -> Void) throws {
        let props = key ? [kVTEncodeFrameOptionKey_ForceKeyFrame: true] as CFDictionary : nil
        try Self.check(VTCompressionSessionEncodeFrame(session, imageBuffer: image, presentationTimeStamp: pts,
            duration: .invalid, frameProperties: props, infoFlagsOut: nil) { status, _, frame in
                output(status, frame)
            })
    }

    // VideoToolbox emits length-prefixed NALs. Each sync picture must carry its own parameter sets.
    static func picture(_ frame: CMSampleBuffer) -> (data: Data, key: Bool)? {
        guard let block = frame.dataBuffer, let format = frame.formatDescription else { return nil }
        let attrs = CMSampleBufferGetSampleAttachmentsArray(frame, createIfNecessary: false) as? [[CFString: Any]]
        let sync = attrs?.first?[kCMSampleAttachmentKey_NotSync] as? Bool != true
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
        let valid = bytes.withUnsafeMutableBytes { (raw: UnsafeMutableRawBufferPointer) in
            guard CMBlockBufferCopyDataBytes(block, atOffset: 0, dataLength: count,
                destination: raw.baseAddress! + start) == noErr else { return false }
            var offset = start
            while offset + 4 <= raw.count {
                let n = Int(raw.loadUnaligned(fromByteOffset: offset, as: UInt32.self).bigEndian)
                guard n >= 2, n <= raw.count - offset - 4 else { return false }
                raw.storeBytes(of: UInt32(1).bigEndian, toByteOffset: offset, as: UInt32.self)
                offset += n + 4
            }
            return offset == raw.count
        }
        return valid ? (bytes, sync) : nil
    }
}
