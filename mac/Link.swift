import Foundation
import VideoToolbox
import Synchronization

// Rust calls back serially on its worker. Only that worker submits video.
// The main thread owns the handle and checks the sender before consuming events.
final class Link {
    enum Event {
        case code(String), paired(Data), admitted(UInt32), frame(UInt32, CVPixelBuffer?)
        case submissionFailed, audio(Data), clipboard(Data), cursor(Data), lost(UInt32), unavailable(UInt32)
    }

    let pairing: Bool
    private var handle: UnsafeMutableRawPointer?
    private let decoder = Decoder()
    private let disconnected = Atomic(false)
    private let frameLock = NSLock()
    private var pending: (UInt32, CVPixelBuffer)?
    private let receive: (Link, Event) -> Void

    init?(address: String, credentials: Data?, receive: @escaping (Link, Event) -> Void) {
        self.receive = receive
        pairing = credentials == nil
        guard credentials?.isEmpty != true else { return nil }
        handle = (credentials ?? Data()).withUnsafeBytes { bytes in
            lumen_start(address, bytes.bindMemory(to: UInt8.self).baseAddress, bytes.count, { raw, kind, seq, data, count in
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
    private func decoded(_ id: UInt32, _ image: CVPixelBuffer?) {
        guard let image else { post(.frame(id, nil)); return }
        let schedule = frameLock.withLock {
            if let pending, Int32(bitPattern: id &- pending.0) <= 0 { return false }
            let empty = pending == nil
            pending = (id, image)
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
        case 1: post(.code(String(decoding: bytes, as: UTF8.self)))
        case 2: post(.paired(Data(bytes)))
        case 3:
            guard !pairing else { return -1 }
            decoder.dimensions = seq
            post(.admitted(seq))
        case 4:
            let ok = try? decoder.submit(bytes) { [weak self] image in self?.decoded(seq, image) }
            if ok != true { post(.submissionFailed); return -1 }
        case 5: post(.audio(Data(bytes)))
        case 6: post(.clipboard(Data(bytes)))
        case 7:
            disconnected.store(true, ordering: .releasing)
            post(.lost(seq))
        case 8: post(.unavailable(seq))
        case 9: post(.cursor(Data(bytes)))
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

    func stop() {
        if let handle { lumen_stop(handle) }
        handle = nil
    }
}
