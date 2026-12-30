import AppKit
import ServiceManagement

if CommandLine.arguments.dropFirst().elementsEqual(["--preflight-screen"]) {
    exit(CGPreflightScreenCaptureAccess() ? 0 : 1)
}

// Before `build.sh remove` takes the app away. Only the app itself can do that.
if CommandLine.arguments.dropFirst().elementsEqual(["--stop-sharing"]) {
    UserDefaults.standard.set(false, forKey: "Hosting")
    guard UserDefaults.standard.synchronize() else { exit(1) }
    do {
        if ![.notRegistered, .notFound].contains(SMAppService.mainApp.status) { try SMAppService.mainApp.unregister() }
        exit(0)
    } catch { exit(1) }
}

let app = NSApplication.shared
let delegate = App()
app.delegate = delegate
app.setActivationPolicy(.regular)
withExtendedLifetime(delegate) { app.run() }
