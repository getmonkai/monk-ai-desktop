// The two small programs of the probe. victim: the user's own program, in front, noting whatever disturbs it. Others: show themselves on purpose.
import AppKit
let mode = CommandLine.arguments.count > 1 ? CommandLine.arguments[1] : "plain"
let file = CommandLine.arguments.count > 2 ? CommandLine.arguments[2] : "-"
final class D: NSObject, NSApplicationDelegate, NSTextViewDelegate {
    var w: NSWindow!, t: NSTextView!, item: NSStatusItem?, n = ["lostActive": 0, "lostKey": 0, "typed": 0]
    func save() { if file != "-" { try? "lostActive \(n["lostActive"]!) lostKey \(n["lostKey"]!) typed \(n["typed"]!) active \(NSApp.isActive)".write(toFile: file, atomically: true, encoding: .utf8) } }
    func hit(_ k: String) { n[k]! += 1; save() }
    func textDidChange(_ x: Notification) { hit("typed") }
    func applicationDidBecomeActive(_ x: Notification) { save() }
    func applicationDidResignActive(_ x: Notification) { hit("lostActive") }
    func applicationDidFinishLaunching(_ x: Notification) {
        w = NSWindow(contentRect: NSRect(x: 100, y: 100, width: 400, height: 300), styleMask: [.titled, .closable], backing: .buffered, defer: false)
        t = NSTextView(frame: w.contentView!.bounds); t.delegate = self; w.contentView!.addSubview(t); w.title = mode
        NotificationCenter.default.addObserver(forName: NSWindow.didResignKeyNotification, object: w, queue: .main) { _ in self.hit("lostKey") }
        if mode == "nohide" { w.canHide = false }
        if mode == "level" { w.level = .floating }
        if mode == "status" { item = NSStatusBar.system.statusItem(withLength: 40); item!.button!.title = "LOUD" }
        let show = { self.w.makeKeyAndOrderFront(nil); self.w.makeFirstResponder(self.t)
            if mode == "activate" || mode == "late" || mode == "victim" { NSApp.activate(ignoringOtherApps: true) }
            if mode == "regardless" || mode == "level" || mode == "nohide" || mode == "late" { self.w.orderFrontRegardless() }
            if mode == "menu" { let m = NSMenu(); m.addItem(withTitle: "One", action: nil, keyEquivalent: ""); m.popUp(positioning: nil, at: .zero, in: self.t) }
            if mode == "popover" { let p = NSPopover(); p.contentViewController = NSViewController(); p.contentViewController!.view = NSView(frame: NSRect(x: 0, y: 0, width: 80, height: 80)); p.show(relativeTo: self.t.bounds, of: self.t, preferredEdge: .maxY) }
            if mode == "modal" { let a = NSAlert(); a.messageText = "Loud"; a.runModal() }
            if mode == "unhide" || mode == "late" { NSApp.unhide(nil) } }
        if mode == "late" { DispatchQueue.main.asyncAfter(deadline: .now() + 5, execute: show) } else { show() }
        save()
    }
}
let d = D(); NSApplication.shared.delegate = d; if mode == "policy" { NSApp.setActivationPolicy(.regular) }; NSApp.run()
