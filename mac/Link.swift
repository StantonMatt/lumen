import Foundation
import os
import QuartzCore
import VideoToolbox
import Synchronization

// Rust calls back serially on its worker. Only that worker submits video.
// The main thread owns the handle and checks the sender before consuming events.
final class Link {
    enum Request {
        case discover, pair(Candidate), connect(Desktop), check(Desktop)
    }

    enum Event {
        case offer(Data)
        case snapshot(String, more: Bool), awaitingApproval(Data, Bool), later(Bool), committing, paired(Data), admitted(UInt32, UInt8), frame(UInt32, VideoFrame?)
        case submissionFailed, clipboard(Data), cursor(Data), lost(UInt32), unavailable(UInt32), status(UInt32, Candidate?, laptop: Bool), quality(UInt32)
        case offers(UInt32), apps(UInt32, Data), way(String)
    }

    let request: Request
    private let vault: Vault
    private var staged: String?
    private var handle: UnsafeMutableRawPointer?
    private let decoder = Decoder()
    // Exactly one of Cancel on the main thread and ACK on the worker wins.
    private let decided = Atomic(false)
    let comparison = Comparison()
    func mayCancel() -> Bool {
        guard case .pair = request else { return true }
        return !decided.exchange(true, ordering: .acquiringAndReleasing)
    }
    private let disconnected = Atomic(false)
    private let frameLock = NSLock()
    private var pending: (UInt32, VideoFrame)?
    private let stats = OSAllocatedUnfairLock(initialState: VideoStats())
    private let receive: (Link, Event) -> Void

    init?(_ request: Request, vault: Vault = Keychain(), takeover: Bool = false, receive: @escaping (Link, Event) -> Void) {
        self.vault = vault
        self.receive = receive
        self.request = request
        let address: String
        var credentials: Data?
        switch request {
        case .discover: address = ""
        case let .pair(candidate): address = candidate.token
        case let .connect(desktop), let .check(desktop):
            address = desktop.target ?? desktop.address
            credentials = desktop.credentials
        }
        guard credentials?.isEmpty != true else { return nil }
        let start = if case .check = request { lumen_check } else { takeover ? lumen_offer : lumen_start }
        handle = (credentials ?? Data()).withUnsafeBytes { bytes in
            let pointer = bytes.isEmpty ? nil : bytes.bindMemory(to: UInt8.self).baseAddress
            return start(address, pointer, bytes.count, { raw, kind, seq, data, count in
                let link = Unmanaged<Link>.fromOpaque(raw!).takeUnretainedValue()
                return link.event(kind, seq, UnsafeBufferPointer(start: data, count: count))
            }, Unmanaged.passUnretained(self).toOpaque())
        }
        if handle == nil { return nil }
    }

    private func post(_ event: Event) {
        DispatchQueue.main.async { [weak self] in
            guard let self, handle != nil else { return }
            if disconnected.load(ordering: .acquiring) {
                guard case .lost = event else { return }
            }
            receive(self, event)
        }
    }

    // Keep a single drawable candidate if the main thread is busy.
    private func decoded(_ id: UInt32, _ image: CVPixelBuffer?, receivedAt: Double) {
        guard let image else {
            stats.withLock { $0.failed += 1 }
            post(.frame(id, nil))
            return
        }
        stats.withLock { $0.decode.record(CACurrentMediaTime() - receivedAt) }
        let schedule = frameLock.withLock {
            if let pending, Int32(bitPattern: id &- pending.0) <= 0 { return false }
            let empty = pending == nil
            pending = (id, VideoFrame(buffer: image, receivedAt: receivedAt, stats: stats))
            return empty
        }
        guard schedule else { return }
        DispatchQueue.main.async { [weak self] in
            guard let self, handle != nil, !disconnected.load(ordering: .acquiring) else { return }
            let frame = frameLock.withLock {
                defer { self.pending = nil }
                return self.pending
            }
            if let (seq, buffer) = frame { receive(self, .frame(seq, buffer)) }
        }
    }

    private func event(_ kind: UInt32, _ seq: UInt32, _ bytes: UnsafeBufferPointer<UInt8>) -> Int32 {
        switch kind {
        case 1:
            guard bytes.isEmpty || bytes.count == 6 || bytes.count == 32 else { post(.lost(2)); return -1 }
            post(.awaitingApproval(Data(bytes), seq == 1))
        case 2: post(.paired(Data(bytes)))
        case 3:
            guard case .connect = request else { return -1 }
            decoder.dimensions = seq
            stats.withLock { $0.start = CACurrentMediaTime() }
            post(.admitted(seq, bytes.first ?? 0))
        case 4:
            let receivedAt = CACurrentMediaTime()
            stats.withLock { $0.received += 1; $0.lastID = Int(seq) }
            let ok = try? decoder.submit(bytes) { [weak self] image in
                self?.decoded(seq, image, receivedAt: receivedAt)
            }
            if ok != true {
                stats.withLock { $0.failed += 1 }
                post(.submissionFailed)
                return -1
            }
        case 6: post(.clipboard(Data(bytes)))
        case 7:
            disconnected.store(true, ordering: .releasing)
            post(.lost(seq))
        case 8: post(.unavailable(seq))
        case 9: post(.cursor(Data(bytes)))
        case 10: post(.snapshot(String(decoding: bytes, as: UTF8.self), more: seq == 1))
        case 11:
            guard case let .pair(candidate) = request, !decided.exchange(true, ordering: .acquiringAndReleasing) else { return -1 }
            // The host may replace the old pin as soon as we acknowledge. Stage separately until SAVED.
            let account = "pending:" + candidate.id
            do { try vault.write(account, JSONEncoder().encode(candidate.paired(Data(bytes)))) }
            catch { return 9 }
            staged = account
            post(.committing)
        case 12:
            let text = String(decoding: bytes, as: UTF8.self)
            post(.status(seq, Candidate(text), laptop: text == "laptop"))
        case 13: post(.quality(seq))
        case 15: post(.offer(Data(bytes)))
        case 16: return comparison.done ? 1 : 0
        case 19: post(.offers(seq))
        case 20: post(.apps(seq, Data(bytes)))
        case 24: post(.way(String(decoding: bytes, as: UTF8.self)))
        case 25:
            comparison.news()
            post(.later(seq == 1))
        default: return -1
        }
        return 0
    }

    @discardableResult
    func send(_ kind: UInt32, _ a: Int32 = 0, _ b: Int32 = 0, _ c: Int32 = 0, data: Data = Data()) -> Bool {
        guard let handle, !disconnected.load(ordering: .acquiring) else { return false }
        return data.withUnsafeBytes { bytes in
            lumen_send(handle, kind, a, b, c, bytes.bindMemory(to: UInt8.self).baseAddress, bytes.count) == 0
        }
    }

    var audioDelay: Double { lumen_audio_delay(handle) }
    var pendingFrame: VideoFrame? { frameLock.withLock { pending?.1 } }

    // Valid on the render thread until the Audio using it stops, which must precede stop().
    var render: Audio.Render {
        let handle = handle
        return { frames, left, right in lumen_audio(handle, frames, left, right) }
    }

    func stop() {
        guard let handle else { return }
        var line = [UInt8](repeating: 0, count: 1024)
        let count = lumen_audio_summary(handle, &line, line.count)
        if count > 0 {
            let summary = String(decoding: line[..<count], as: UTF8.self)
            Logger(subsystem: "org.lumen.client", category: "audio").notice("Native audio summary: \(summary, privacy: .public)")
        }
        lumen_stop(handle)
        if let staged { _ = vault.delete(staged) }
        self.handle = nil
        let snapshot = stats.withLock { $0 }
        if let summary = snapshot.summary(at: CACurrentMediaTime()) {
            Logger(subsystem: "org.lumen.client", category: "video").notice("Native session summary: \(summary, privacy: .public)")
        }
    }
}
