import Foundation
import QuartzCore
import Synchronization

/// Notices when the encoder doesn't come back. macOS has once taken a picture and never returned. Such a call blocks the queue
/// it was made on, so this one has its own.
final class Stuck: Sendable {
    private struct State {
        /// What is still out, and until when each may be.
        var out = [(what: String, number: Int, since: Double, due: Double)](), last = 0, over = false
        /// How long it took to make the encoder. The one that got stuck had taken 2 s instead of 0.1.
        var made = 0.0
    }
    private let state = Mutex(State())
    private let timer = DispatchSource.makeTimerSource(queue: .global(qos: .userInitiated))

    /// `overdue` is called once, with what didn't come back.
    init(every seconds: Double = 0.2, _ overdue: @escaping @Sendable (String) -> Void) {
        timer.schedule(deadline: .now() + seconds, repeating: seconds)
        timer.setEventHandler { [weak self] in
            guard let self else { return }
            let late: String? = state.withLock { s in
                let now = CACurrentMediaTime(), late = s.out.filter { $0.due <= now }
                guard !s.over, let first = late.first else { return nil }
                s.over = true
                // The creation is number 1.
                return "\(late.map(\.what).joined(separator: " and ")), picture \(first.number - 1), made in \(Int(s.made * 1000)) ms"
            }
            if let late {
                timer.cancel()
                overdue(late)
            }
        }
        timer.resume()
    }

    /// These went out and have to come back within so many seconds, under the number returned. Later answers don't make up for
    /// one that is missing.
    func out(_ what: String..., within limit: Double) -> Int {
        let now = CACurrentMediaTime()
        return state.withLock { s in
            s.last += 1
            s.out += what.map { ($0, s.last, now, now + limit) }
            return s.last
        }
    }

    func back(_ what: String, _ number: Int) {
        state.withLock {
            guard let i = $0.out.firstIndex(where: { $0.what == what && $0.number == number }) else { return }
            let one = $0.out.remove(at: i)
            if what == "creation" { $0.made = CACurrentMediaTime() - one.since }
        }
    }

    func stop() {
        state.withLock { $0.over = true }
        timer.cancel()
    }
    deinit { timer.cancel() }
}
