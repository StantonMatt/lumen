import ApplicationServices
import QuartzCore
import ScreenCaptureKit
import Synchronization
import VideoToolbox
import os

// A session owns its media reference until its last callback. Stream lifecycle is
// on the main actor. Only the video queue touches the encoder or pending image.
final class Capture: NSObject, SCStreamDelegate, SCStreamOutput, @unchecked Sendable {
    let media: HostMedia
    private let run: HostRun
    private let display: CGDirectDisplayID
    private let panel: CGDisplayMode?
    private(set) var size: (width: Int, height: Int) // Fixed once capture starts.
    private(set) var whole: (width: Int, height: Int) // The same for all of the screen.
    /// What the viewer shall see, in points on the screen, or all of it.
    @MainActor var wanted: CGRect?
    private let part: (points: CGRect, x: Int, y: Int)?
    private let goesOn: Bool
    private let halved: Bool, perSecond: Int
    private let video = DispatchQueue(label: "org.lumen.capture", qos: .userInteractive)
    private let sender = DispatchQueue(label: "org.lumen.send", qos: .userInteractive)
    private let audio = DispatchQueue(label: "org.lumen.sound", qos: .userInteractive)
    @MainActor private var stream: SCStream?
    @MainActor private var stopped = false
    private var encoder: HostEncoder?, spare: HostEncoder?, preparing = false
    private var latest: CVPixelBuffer?
    private var underway = 0, pending = false, movement = Movement()
    private lazy var page = Page(width: size.width, height: size.height)
    private var asking = false
    private var captured = 0, skipped = 0, encoded = Timings(), dropped = 0
    private var heard = 0.0, holes = 0, missing = 0.0 // Until when there was sound, and what of it never came.
    private var checkAck: DispatchTime?
    private var retryAfter = DispatchTime.now()
    /// Both viewers give up 5 s after they've connected, so a stuck encoder has to be noticed well before that.
    private static let patience = 2.0
    private let stuck: Stuck, left = Atomic(false)
    private var granted = 0 // Pictures that Rust still waits for. Only on the sender queue.
    private let repairs = Mutex(Repairs())

    /// After another capture that got stuck, with its size: a picture never changes it within a session.
    init(_ media: HostMedia, run: HostRun, after old: Capture? = nil, showing part: CGRect? = nil, stuck: @escaping @Sendable () -> Void = {}) {
        self.stuck = Stuck {
            Logger(subsystem: "org.lumen.client", category: "host").error("Encoder stuck: \($0, privacy: .public)")
            stuck()
        }
        goesOn = old != nil
        self.media = media
        self.run = run
        display = run.display
        whole = old?.whole ?? run.size
        let bounds = CGDisplayBounds(display), cut = part.map { HostApps.cut($0, bounds, of: run.size) }
        self.part = cut.map { ($0.points, $0.x, $0.y) }
        size = cut.map { ($0.width, $0.height) } ?? whole
        wanted = part
        // Of 120 Hz, take every second. macOS reports 0 for some screens.
        panel = CGDisplayCopyDisplayMode(display)
        let hz = panel?.refreshRate ?? 0
        halved = hz > 100
        perSecond = hz > 0 ? Int((halved ? hz / 2 : hz).rounded()) : 60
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
            // The viewer's answer has usually arrived by now. Nothing waits for it.
            if let panel, !goesOn {
                whole = HostEncoder.size(panel.pixelWidth, panel.pixelHeight, shown: lumen_video_size(media.pointer))
                size = whole
            }
            (config.width, config.height) = size
            if let part { config.sourceRect = part.points }
            // The capture before this one has let go of the session, so its next picture is the first of this view.
            if goesOn && !lumen_video_view(media.pointer, UInt16(part?.x ?? 0), UInt16(part?.y ?? 0), UInt16(part == nil ? 0 : size.width),
                                           UInt16(size.height)) { return end() }
            run.sees(part?.points)
            // With 1/60 s, macOS leaves out every refresh of a 60 Hz screen that comes a little early.
            config.minimumFrameInterval = halved ? CMTime(value: 9, timescale: 600) : .zero
            lumen_video_pictures(media.pointer, UInt32(perSecond))
            config.queueDepth = 6 // Three are kept here: two underway and the newest.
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
        stuck.stop()
        stream?.stopCapture(completionHandler: nil)
        stream = nil
        // Invalidate on the submission queue, never from a VideoToolbox callback.
        video.async { self.encoder = nil; self.spare = nil; self.latest = nil; self.page.close() }
    }

    /// The encoder is stuck, and with it the video queue. Another capture goes on with the session, so Rust gets an empty packet
    /// for each picture it waits for. Nothing here may send one after that.
    @MainActor func leave(_ next: @escaping @MainActor () -> Void) {
        left.store(true, ordering: .relaxed)
        stop()
        sender.async { [self] in
            for _ in 0..<granted { _ = lumen_video_packet(media.pointer, nil, 0, false) }
            granted = 0
            DispatchQueue.main.async(execute: next)
        }
    }

    /// Not after `leave`, when a late error is only the old encoder's. Disconnect still counts then.
    func end(byUser: Bool = false) {
        if byUser || !left.load(ordering: .relaxed) { lumen_media_end(media.pointer, byUser) }
    }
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
        let rects = (info.first?[.dirtyRects] as? [CFDictionary] ?? []).compactMap(CGRect.init(dictionaryRepresentation:))
        let now = CACurrentMediaTime()
        movement.changed(rects, of: CGSize(width: size.width, height: size.height), waiting: pending, typing: now - run.typed < 1, at: now)
        if !movement.large { page.touch(rects) }
        pending = true
        submit()
    }

    /// The viewer may say that it takes small repairs only once the encoder has been made, and no encoder can be told later. So
    /// another one is made beside it, and takes over with the next key picture that is due anyway. Nothing waits for it, as that now
    /// and then takes 2 s. Its first picture leads nowhere: until that is back, no encoder may be told anything.
    private func prepare() {
        guard let encoder, !encoder.repairs, !preparing, encoded.count > 0, lumen_video_repairs(media.pointer) else { return }
        preparing = true
        nonisolated(unsafe) let image = latest
        let (size, perSecond, video) = (size, perSecond, video)
        DispatchQueue.global(qos: .userInitiated).async { [weak self] in
            guard let image, let made = try? HostEncoder(width: size.width, height: size.height, bitrate: 4_400_000, lowLatency: true,
                                                         perSecond: perSecond, repairs: true) else { return }
            let done = DispatchSemaphore(value: 0), good = Atomic(true)
            for key in [true, false] { // It leaves out what follows a key picture. That mustn't be the one somebody waits for.
                try? made.encode(image, at: CMClockGetTime(CMClockGetHostTimeClock()), key: key) { status, _ in
                    if status != noErr { good.store(false, ordering: .relaxed) }
                    done.signal()
                }
            }
            let end = DispatchTime.now() + 5
            guard done.wait(timeout: end) == .success, done.wait(timeout: end) == .success, good.load(ordering: .relaxed) else { return }
            nonisolated(unsafe) let next = made
            video.async { [weak self] in if self?.encoder != nil { self?.spare = next } }
        }
    }

    // Loss can arrive after ScreenCaptureKit has stopped delivering changes.
    private func refresh() {
        prepare()
        // The encoder left the last one out.
        if underway == 0 && !page.open && (pending || movement.again(at: CACurrentMediaTime()) && lumen_video_shown(media.pointer)) { submit() }
        if underway == 0 && latest != nil && DispatchTime.now() >= retryAfter {
            let overdue = checkAck.map { $0 <= .now() } ?? false
            if overdue { checkAck = nil }
            if lumen_video_refresh(media.pointer, overdue) {
                retryAfter = .now() + .milliseconds(100)
                submit(changed: 0, recovery: overdue)
            }
        }
        video.asyncAfter(deadline: .now() + .milliseconds(33)) { [weak self] in self?.refresh() }
    }

    /// Rust has to be asked for each part of a page, and says no until the last one is nearly out.
    private func ask() {
        guard page.open, !asking else { return }
        asking = true
        video.asyncAfter(deadline: .now() + .milliseconds(4)) { [weak self] in
            guard let self else { return }
            asking = false
            if pending || page.open { submit() }
            ask()
        }
    }

    // Rust lets two be underway: one is encoded while the last one leaves.
    private func submit(changed: UInt32 = .max, recovery: Bool = false) {
        var next = LumenPicture()
        let start = CACurrentMediaTime(), sinceInput = start - run.moved.load(ordering: .relaxed), sinceKey = start - run.paged
        let large = pending && movement.large, repair = changed == 0 && page.open
        let part = page.open && !repair && !large && !page.waits(at: start), again = !pending && !page.open && changed != 0
        guard let latest, !left.load(ordering: .relaxed),
              (part ? lumen_video_part(media.pointer, &next) : lumen_video_next(media.pointer, changed, &next)) == 1 else { return }
        sender.async { [self] in
            if left.load(ordering: .relaxed) { _ = lumen_video_packet(media.pointer, nil, 0, false) } else { granted += 1 }
        }
        let bitrate = Int(next.bits_per_second)
        let fresh = !repair && large && movement.page(sinceInput: min(sinceInput, sinceKey), at: start)
        let (token, mends) = repairs.withLock { ($0.seen(next.seen), next.repair && $0.ready) }, key = next.key && !mends
        var image = latest, expected = 0.0
        if repair {
            image = page.composed(latest)
        } else if fresh {
            (image, expected) = page.start(latest, bitrate: bitrate, coarse: movement.coarse || movement.sharp || bitrate <= 8_000_000, after: movement.sharp)
        } else if part {
            (image, expected) = page.part(latest, bitrate: bitrate)
        } else if page.open && !large {
            image = page.small(latest, at: start)
        } else {
            if page.open { movement.interrupts(at: start) }
            image = page.whole(latest)
        }
        do {
            if key, let encoder, let spare {
                let number = stuck.out("change", within: Self.patience)
                // The old one's pictures have to be on the sender queue before this one, which is the first of the new numbers.
                VTCompressionSessionCompleteFrames(encoder.session, untilPresentationTimeStamp: .invalid)
                (self.encoder, self.spare) = (spare, nil)
                stuck.back("change", number)
            }
            let codec: HostEncoder
            if let encoder { codec = encoder }
            else {
                let made = stuck.out("creation", within: 5) // Now and then this alone takes 2 s.
                codec = try HostEncoder(width: size.width, height: size.height, bitrate: bitrate, lowLatency: true, perSecond: perSecond,
                                        repairs: lumen_video_repairs(media.pointer))
                stuck.back("creation", made)
                encoder = codec
            }
            let number = stuck.out("call", "answer", within: Self.patience)
            defer { stuck.back("call", number) }
            // The same screen again may take half as much more. It then gets sharp in half the time, and still leaves in about 20 ms.
            try codec.update(again && bitrate > 8_000_000 ? bitrate * 3 / 2 : bitrate)
            var finest: Int, moves: Bool
            if part || page.open || fresh && bitrate <= 8_000_000 {
                (finest, moves) = (repair ? 1 : movement.part(bitrate: bitrate, at: start), false)
            } else { (finest, moves) = movement.next(new: pending, sinceInput: sinceInput, sinceKey: sinceKey, bitrate: bitrate, at: start) }
            if mends { finest = Repairs.limit(finest, moves: moves, last: movement.quantizer) }
            let before = movement.quantizer, sent = movement.sending(finest, whole: key || large && !part)
            // No limit on a new encoder until its first picture has come back. One once got stuck there.
            if encoded.count > 0 { codec.limit(finest) }
            let owed = next.key, moved = moves, repairable = codec.repairs // For the queues that go on from here.
            if key { movement.sharpen(at: start, lost: true) }
            underway += 1
            pending = pending && repair
            checkAck = nil
            defer { ask() }
            try codec.encode(image, at: CMClockGetTime(CMClockGetHostTimeClock()), key: key, repair: mends, shown: token) { [weak self] status, frame in
                guard let self else { return }
                stuck.back("answer", number)
                guard status == noErr else { return end() }
                let elapsed = CACurrentMediaTime() - start
                let picture = frame.flatMap(HostEncoder.picture)
                if frame != nil && picture == nil { return end() }
                video.async { self.movement.drawn(picture == nil ? before : picture?.head?.quantizer, number: sent) }
                if again, let picture { video.async { self.movement.repeated(picture.data.count) } }
                if moved, let picture { video.async { self.movement.took(Double(picture.data.count * 8) / Double(bitrate), asked: start) } }
                if let picture, !owed, !picture.key { video.async { self.page.took(picture.data.count, expected: expected) } }
                // As coarse as a key picture, so it goes the same way from there.
                if mends, let drawn = picture?.head?.quantizer, drawn > 33 {
                    video.async { self.movement.sharpen(at: CACurrentMediaTime(), lost: true) }
                }
                sender.async {
                    guard !self.left.load(ordering: .relaxed) else { return }
                    self.granted -= 1
                    // Its own head says what a repair builds on, so one on a picture that the viewer lacks never leaves.
                    let far = picture.map { !$0.key && (mends || repairable && $0.head.map { $0.back > 1 } ?? false) } ?? false
                    let base = far ? self.repairs.withLock { $0.base(picture?.head) } ?? .max : 0
                    let live = (picture?.data ?? Data()).withUnsafeBytes {
                        let data = $0.bindMemory(to: UInt8.self).baseAddress
                        return far ? lumen_video_repair(self.media.pointer, data, $0.count, base)
                            : lumen_video_packet(self.media.pointer, data, $0.count, picture?.key ?? false)
                    }
                    if let picture {
                        let id = lumen_video_sent(self.media.pointer)
                        self.repairs.withLock { $0.left(id, picture.head, token: picture.token) }
                    }
                    if live { self.video.async { self.finished(picture == nil ? nil : elapsed, recovery, step: again && bitrate <= 8_000_000) } }
                }
            }
        } catch { end() }
    }

    private func finished(_ elapsed: Double?, _ recovery: Bool, step: Bool) {
        underway -= 1
        guard let elapsed else {
            dropped += 1
            if step {
                movement.left()
                if pending { submit() } // A letter that has come meanwhile.
            } else if underway == 0 && !page.open { pending = true } // Otherwise a newer one is leaving, or the next part brings it.
            return
        }
        encoded.record(elapsed)
        // One probe for a lost final picture. Never loop on a missing ACK.
        if !recovery && underway == 0 { checkAck = .now() + .milliseconds(500) }
        if pending || page.open { submit() }
    }

    private func sound(_ sample: CMSampleBuffer) throws {
        guard let format = sample.formatDescription,
              let description = CMAudioFormatDescriptionGetStreamBasicDescription(format)?.pointee,
              description.mFormatID == kAudioFormatLinearPCM, description.mSampleRate == 48_000,
              description.mChannelsPerFrame == 2, description.mBitsPerChannel == 32,
              description.mFormatFlags & kAudioFormatFlagIsFloat != 0 else { return end() }
        let n = sample.numSamples
        guard n > 0 else { return }
        // If macOS leaves out a block, only its time tells.
        let at = sample.presentationTimeStamp.seconds
        if heard > 0 && at - heard > 0.001 { (holes, missing) = (holes + 1, missing + at - heard) }
        heard = at + Double(n) / 48_000
        try sample.withAudioBufferList { buffers, _ in
            try sendStereo(buffers, frames: n) { lumen_audio_packet(media.pointer, $0, n) }
        }
    }

    deinit {
        var summary = "cap=\(captured) coal=\(skipped) finished=\(encoded.count) dropped=\(dropped) encode_ms_p50/p95/p99=\(encoded.percentiles) sound_holes=\(holes) sound_missing_ms=\(Int(missing * 1000))"
        if !left.load(ordering: .relaxed) { // Otherwise the session goes on with another capture.
            var line = [UInt8](repeating: 0, count: 1024)
            let count = lumen_media_summary(media.pointer, &line, line.count)
            summary = String(decoding: line[..<count], as: UTF8.self) + " | " + summary
        }
        Logger(subsystem: "org.lumen.client", category: "host").notice("Native host session summary: \(summary, privacy: .public)")
    }
}
