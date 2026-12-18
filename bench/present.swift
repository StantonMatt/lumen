import AppKit
import os

// Drive a transparent drawable with decoded-frame offsets. Never read the screen or take focus.
let arrivals = String(decoding: FileHandle.standardInput.readDataToEndOfFile(), as: UTF8.self)
    .split(separator: "\n").map { Double($0)! }
guard let device = MTLCreateSystemDefaultDevice(), let initialQueue = device.makeCommandQueue(),
      !arrivals.isEmpty, arrivals == arrivals.sorted(), arrivals.first! >= 0, arrivals.last! <= 120 else { exit(2) }
func available() -> Bool {
    let screen = CGMainDisplayID()
    guard let session = CGSessionCopyCurrentDictionary() as? [String: Any] else { return false }
    return CGDisplayIsAsleep(screen) == 0 && CGDisplayIsActive(screen) != 0
        && session["CGSSessionScreenIsLocked"] as? Bool != true
        && NSRunningApplication.runningApplications(withBundleIdentifier: "org.lumen.client").isEmpty
}
guard available() else { exit(3) }
let queue = initialQueue
let layer = CAMetalLayer()
layer.device = device
layer.framebufferOnly = false
layer.displaySyncEnabled = false
layer.isOpaque = false
let app = NSApplication.shared
app.setActivationPolicy(.prohibited)
let window = NSWindow(contentRect: NSRect(x: 1, y: 1, width: 8, height: 8),
                      styleMask: [.borderless], backing: .buffered, defer: false)
window.isOpaque = false
window.backgroundColor = .clear
window.hasShadow = false
window.ignoresMouseEvents = true
window.isExcludedFromWindowsMenu = true
window.contentView!.wantsLayer = true
window.contentView!.layer!.backgroundColor = NSColor.clear.cgColor
layer.frame = window.contentView!.bounds
layer.drawableSize = CGSize(width: 64, height: 64)
window.contentView!.layer!.addSublayer(layer)
window.orderBack(nil)
defer { window.orderOut(nil) }

func visible() -> Bool {
    window.isOnActiveSpace && window.occlusionState.contains(.visible)
}

let times = OSAllocatedUnfairLock(initialState: [Int: Double]())
let start = CACurrentMediaTime() + 0.35
func draw(_ index: Int) {
    guard let drawable = layer.nextDrawable(), let command = queue.makeCommandBuffer() else { exit(4) }
    let pass = MTLRenderPassDescriptor()
    let color = pass.colorAttachments[0]!
    color.texture = drawable.texture
    color.loadAction = .clear
    color.clearColor = MTLClearColorMake(0, 0, 0, 0)
    color.storeAction = .store
    command.makeRenderCommandEncoder(descriptor: pass)!.endEncoding()
    drawable.addPresentedHandler { drawable in
        times.withLock { $0[index] = drawable.presentedTime > 0 ? drawable.presentedTime - start : 0 }
    }
    command.present(drawable)
    command.commit()
}

var index = 0
var delivered = [Double]()
let timer = DispatchSource.makeTimerSource(flags: .strict, queue: .main)
func schedule() {
    if index < arrivals.count {
        timer.schedule(deadline: .now() + max(0, start + arrivals[index] - CACurrentMediaTime()), leeway: .nanoseconds(0))
    } else { timer.cancel() }
}
timer.setEventHandler {
    let i = index
    delivered.append(CACurrentMediaTime() - start)
    draw(i)
    index += 1
    schedule()
}
schedule()
timer.resume()
while CACurrentMediaTime() < start + arrivals.last! + 0.4 {
    // AppKit publishes the initial occlusion state during the warmup.
    if !available() || (CACurrentMediaTime() >= start && !visible()) { exit(3) }
    if let event = app.nextEvent(matching: .any, until: Date(timeIntervalSinceNow: 0.1), inMode: .default, dequeue: true) {
        app.sendEvent(event)
    }
}
guard visible() else { exit(3) }
let result = times.withLock { $0 }
guard delivered.count == arrivals.count else { exit(5) }
for i in arrivals.indices { print(result[i] ?? -1, delivered[i]) }
