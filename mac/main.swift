import AppKit

if CommandLine.arguments.dropFirst().elementsEqual(["--preflight-screen"]) {
    exit(CGPreflightScreenCaptureAccess() ? 0 : 1)
}

let app = NSApplication.shared
let delegate = App()
app.delegate = delegate
app.setActivationPolicy(.regular)
withExtendedLifetime(delegate) { app.run() }
