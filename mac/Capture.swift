import ApplicationServices
import QuartzCore
import ScreenCaptureKit
import VideoToolbox
import os

// A session owns its media reference until its last callback. Stream lifecycle is
// on the main actor. Only the video queue touches the encoder or pending image.
final class Capture: NSObject, SCStreamDelegate, SCStreamOutput, @unchecked Sendable {
    private let media: HostMedia
    private let display: CGDirectDisplayID
    private let size: (width: Int, height: Int)
    private let video = DispatchQueue(label: "org.lumen.capture", qos: .userInteractive)
    private let sender = DispatchQueue(label: "org.lumen.send", qos: .userInteractive)
    private let audio = DispatchQueue(label: "org.lumen.sound", qos: .userInteractive)
    @MainActor private var stream: SCStream?
    @MainActor private var stopped = false
    private var encoder: HostEncoder?
    private var latest: CVPixelBuffer?
    private var sending = false, pending = false
    private var captured = 0, skipped = 0, encoded = Timings(), dropped = 0
    private var checkAck: DispatchTime?
    private var retryAfter = DispatchTime.now()

    init(_ media: HostMedia, run: HostRun) {
        self.media = media
        display = run.display
        size = run.size
    }

    @MainActor private var active: Bool {
        !stopped && availableDisplay(display) && AXIsProcessTrusted() && CGPreflightScreenCaptureAccess()
    }

    @MainActor func start() async {
        guard active else { return end() }
        do {
            let content = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: true)
            guard active, let screen = content.displays.first(where: { $0.displayID == display }) else { return end() }
            let config = SCStreamConfiguration()
            (config.width, config.height) = size
            config.minimumFrameInterval = CMTime(value: 1, timescale: 60)
            config.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
            // As every host sends it. Unless told, macOS takes the display's own colours and any matrix.
            config.colorSpaceName = CGColorSpace.sRGB
            config.colorMatrix = CGDisplayStream.yCbCrMatrix_ITU_R_709_2
            config.showsCursor = false
            config.capturesAudio = true
            config.excludesCurrentProcessAudio = true
            config.sampleRate = 48_000
            config.channelCount = 2
            let filter = SCContentFilter(display: screen, excludingWindows: [])
            let source = SCStream(filter: filter, configuration: config, delegate: self)
            try source.addStreamOutput(self, type: .screen, sampleHandlerQueue: video)
            try source.addStreamOutput(self, type: .audio, sampleHandlerQueue: audio)
            try await source.startCapture()
            guard active else { try await source.stopCapture(); return end() }
            stream = source
            video.async { self.refresh() }
        } catch { end() }
    }

    @MainActor func stop() {
        stopped = true
        stream?.stopCapture(completionHandler: nil)
        stream = nil
        // Invalidate on the submission queue, never from a VideoToolbox callback.
        video.async { self.encoder = nil; self.latest = nil }
    }

    func end(byUser: Bool = false) { lumen_media_end(media.pointer, byUser) }
    func stream(_ stream: SCStream, didStopWithError error: Error) { end() }

    func stream(_ stream: SCStream, didOutputSampleBuffer sample: CMSampleBuffer, of type: SCStreamOutputType) {
        guard sample.isValid else { return }
        if type == .audio {
            do { try sound(sample) } catch { end() }
            return
        }
        guard type == .screen,
              let info = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: false) as? [[SCStreamFrameInfo: Any]],
              let raw = info.first?[.status] as? Int, let status = SCFrameStatus(rawValue: raw) else { return }
        if status == .idle || status == .started { return }
        guard status == .complete, let image = sample.imageBuffer,
              CVPixelBufferGetWidth(image) == size.width, CVPixelBufferGetHeight(image) == size.height else { return end() }
        captured += 1
        if pending { skipped += 1 }
        latest = image
        pending = true
        if !sending { submit() }
    }

    // Loss can arrive after ScreenCaptureKit has stopped delivering changes.
    private func refresh() {
        if !sending && latest != nil && DispatchTime.now() >= retryAfter {
            let overdue = checkAck.map { $0 <= .now() } ?? false
            if overdue { checkAck = nil }
            if lumen_video_refresh(media.pointer, overdue) {
                retryAfter = .now() + .milliseconds(100)
                submit(recovery: overdue)
            }
        }
        video.asyncAfter(deadline: .now() + .milliseconds(33)) { [weak self] in self?.refresh() }
    }

    private func submit(recovery: Bool = false) {
        let budget = lumen_video_budget(media.pointer)
        guard budget != 0, let image = latest else { return }
        let bitrate = Int(budget & 0x7fff_ffff)
        do {
            let codec: HostEncoder
            if let encoder { codec = encoder; try codec.update(bitrate) }
            else {
                codec = try HostEncoder(width: size.width, height: size.height, bitrate: bitrate, lowLatency: true)
                encoder = codec
            }
            sending = true
            pending = false
            checkAck = nil
            let start = CACurrentMediaTime()
            try codec.encode(image, at: CMClockGetTime(CMClockGetHostTimeClock()), key: budget >> 31 != 0) { [weak self] status, frame in
                guard let self else { return }
                guard status == noErr else { return end() }
                guard let frame else {
                    video.async {
                        self.dropped += 1
                        self.retryAfter = .now() + .milliseconds(100)
                        self.finished()
                    }
                    return
                }
                let elapsed = CACurrentMediaTime() - start
                guard let picture = HostEncoder.picture(frame) else { return end() }
                sender.async {
                    let live = picture.data.withUnsafeBytes {
                        lumen_video_packet(self.media.pointer, $0.bindMemory(to: UInt8.self).baseAddress, $0.count, picture.key)
                    }
                    if live { self.video.async {
                        self.encoded.record(elapsed)
                        // One probe for a lost final picture. Never loop on a missing ACK.
                        if !recovery { self.checkAck = .now() + .milliseconds(500) }
                        self.finished()
                    } }
                }
            }
        } catch { end() }
    }

    private func finished() {
        sending = false
        if pending { submit() }
    }

    private func sound(_ sample: CMSampleBuffer) throws {
        guard let format = sample.formatDescription,
              let description = CMAudioFormatDescriptionGetStreamBasicDescription(format)?.pointee,
              description.mFormatID == kAudioFormatLinearPCM, description.mSampleRate == 48_000,
              description.mChannelsPerFrame == 2, description.mBitsPerChannel == 32,
              description.mFormatFlags & kAudioFormatFlagIsFloat != 0 else { return end() }
        let n = sample.numSamples
        guard n > 0 else { return }
        try sample.withAudioBufferList { buffers, _ in
            try sendStereo(buffers, frames: n) { lumen_audio_packet(media.pointer, $0, n) }
        }
    }

    deinit {
        let summary = "cap=\(captured) coal=\(skipped) enc=\(encoded.count) dropped=\(dropped) encode_ms_p50/p95/p99=\(encoded.percentiles)"
        Logger(subsystem: "org.lumen.client", category: "host").notice("Native host session summary: \(summary, privacy: .public)")
    }
}
