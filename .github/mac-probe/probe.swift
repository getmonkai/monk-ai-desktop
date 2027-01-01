// Throwaway: does a program that is started hidden stay unseen while it is worked through the Accessibility interface?
import AppKit
import ApplicationServices

setvbuf(stdout, nil, _IONBF, 0)
typealias El = AXUIElement
func now() -> Double { ProcessInfo.processInfo.systemUptime * 1000 }
func nap(_ s: Double) { Thread.sleep(forTimeInterval: s) }

func get(_ e: El, _ a: String) -> AnyObject? { var v: AnyObject?; return AXUIElementCopyAttributeValue(e, a as CFString, &v) == .success ? v : nil }
func str(_ e: El, _ a: String) -> String { get(e, a) as? String ?? "" }
func kids(_ e: El) -> [El] { get(e, "AXChildren") as? [El] ?? [] }
func all(_ e: El, _ depth: Int = 0) -> [El] { depth > 25 ? [] : [e] + kids(e).flatMap { all($0, depth + 1) } }
func windows(_ p: pid_t) -> [El] { get(AXUIElementCreateApplication(p), "AXWindows") as? [El] ?? [] }
func say(_ e: El) -> String { "\(str(e, "AXRole"))/\(str(e, "AXSubrole")) t='\(str(e, "AXTitle"))' d='\(str(e, "AXDescription"))' v='\(String(describing: get(e, "AXValue") ?? "-" as NSString).prefix(40))'" }
func press(_ e: El, _ a: String = "AXPress") -> Int32 { AXUIElementPerformAction(e, a as CFString).rawValue }
func front() -> pid_t { var v: AnyObject?; guard AXUIElementCopyAttributeValue(AXUIElementCreateSystemWide(), "AXFocusedApplication" as CFString, &v) == .success, let x = v else { return -1 }; var p: pid_t = 0; AXUIElementGetPid(x as! El, &p); return p }
func name(_ p: pid_t) -> String { NSRunningApplication(processIdentifier: p)?.localizedName ?? "pid \(p)" }

struct Seen { var owner: String; var layer: Int; var size: String; var alpha: Double; var first: Double; var last: Double }
final class Watch {
    var on = true, seen: [Int: Seen] = [:], looks = 0, gap = 0.0, fronts: [String] = []
    let old: Set<Int>, done = DispatchSemaphore(value: 0), done2 = DispatchSemaphore(value: 0)
    static func list() -> [[String: Any]] { CGWindowListCopyWindowInfo([.optionOnScreenOnly], kCGNullWindowID) as? [[String: Any]] ?? [] }
    init() {
        old = Set(Watch.list().map { $0["kCGWindowNumber"] as! Int })
        Thread.detachNewThread { [self] in
            var last = now()
            while on {
                let t = now(); gap = max(gap, t - last); last = t; looks += 1
                for w in Watch.list() {
                    let n = w["kCGWindowNumber"] as! Int
                    if old.contains(n) { continue }
                    if seen[n] != nil { seen[n]!.last = t; continue }
                    let b = w["kCGWindowBounds"] as! [String: Any]
                    seen[n] = Seen(owner: w["kCGWindowOwnerName"] as? String ?? "?", layer: w["kCGWindowLayer"] as! Int, size: "\(b["Width"]!)x\(b["Height"]!)", alpha: w["kCGWindowAlpha"] as? Double ?? -1, first: t, last: t)
                }
                usleep(3000)
            }
            done.signal()
        }
        Thread.detachNewThread { [self] in
            var was = front()
            while on { let f = front(); if f != was { fronts.append("\(name(was))>\(name(f))"); was = f }; usleep(5000) }
            done2.signal()
        }
    }
    func end(_ what: String) {
        on = false; done.wait(); done2.wait()
        let s = seen.values.map { "\($0.owner) layer \($0.layer) \($0.size) alpha \($0.alpha) for \(Int($0.last - $0.first)) ms" }
        print("== \(s.isEmpty && fronts.isEmpty ? "CLEAN" : "SHOWN") \(what): windows \(s), front \(fronts), looks \(looks), longest gap \(Int(gap)) ms; \(victim())")
    }
}

var victimFile = "", mark = ""
func victim() -> String { "user's app: " + ((try? String(contentsOfFile: victimFile, encoding: .utf8)) ?? "?").replacingOccurrences(of: "\n", with: " ") + " clipboard \(NSPasteboard.general.changeCount)" }

func launch(_ path: String, hidden: Bool = true, args: [String] = ["-ApplePersistenceIgnoreState", "YES"]) -> NSRunningApplication? {
    let c = NSWorkspace.OpenConfiguration()
    c.activates = !hidden; c.hides = hidden; c.addsToRecentItems = false; c.createsNewApplicationInstance = true; c.arguments = args; c.promptsUserIfNeeded = false
    let s = DispatchSemaphore(value: 0); var out: NSRunningApplication?
    NSWorkspace.shared.openApplication(at: URL(fileURLWithPath: path), configuration: c) { a, e in out = a; if let e { print("   launch error \(e.localizedDescription)") }; s.signal() }
    _ = s.wait(timeout: .now() + 20)
    return out
}
func hiddenAX(_ p: pid_t) -> String { String(describing: get(AXUIElementCreateApplication(p), "AXHidden") ?? "?" as NSString) }
func menu(_ p: pid_t, _ path: [String]) -> El? {
    guard let bar = get(AXUIElementCreateApplication(p), "AXMenuBar") else { return nil }
    var at = bar as! El
    for t in path {
        var k = kids(at); if k.count == 1, str(k[0], "AXRole") == "AXMenu" { k = kids(k[0]) }
        guard let n = k.first(where: { str($0, "AXTitle").hasPrefix(t) }) else { return nil }
        at = n
    }
    return at
}
func gone(_ a: NSRunningApplication) { a.forceTerminate(); kill(a.processIdentifier, SIGKILL); nap(0.7) }

func appTest(_ path: String) {
    guard FileManager.default.fileExists(atPath: path) else { print("-- no \(path)"); return }
    let n = (path as NSString).lastPathComponent
    let w = Watch(), t = now()
    guard let a = launch(path) else { w.end("\(n) did not start"); return }
    let p = a.processIdentifier
    var first = -1.0
    while now() - t < 8000 { if first < 0, !windows(p).isEmpty { first = now() - t }; nap(0.05) }
    let ws = windows(p), els = ws.flatMap { all($0) }
    var roles: [String: Int] = [:]; for e in els { roles[str(e, "AXRole"), default: 0] += 1 }
    print("-- \(n): pid \(p), AXWindows \(ws.count) after \(Int(first)) ms, hidden \(hiddenAX(p)), elements \(els.count), roles \(roles.sorted { $0.key < $1.key }.map { "\($0.key):\($0.value)" })")
    for x in ws { print("   \(say(x))") }
    w.end("\(n) open and read"); gone(a)
}

func textEdit() {
    let te = "/System/Applications/TextEdit.app"
    var w = Watch()
    guard let a = launch(te) else { w.end("TextEdit no start"); return }
    let p = a.processIdentifier; nap(4)
    print("-- TextEdit windows at start:"); windows(p).forEach { print("   \(say($0))") }
    w.end("TextEdit start")
    w = Watch()
    if let m = menu(p, ["File", "New"]) { print("   File>New \(press(m))") } else { print("   no File>New") }
    nap(2); windows(p).forEach { print("   \(say($0))") }
    w.end("TextEdit File>New by menu item")
    guard let area = windows(p).flatMap({ all($0) }).first(where: { str($0, "AXRole") == "AXTextArea" }) else { print("   no text area"); gone(a); return }
    w = Watch()
    print("   set value \(AXUIElementSetAttributeValue(area, "AXValue" as CFString, "hello one" as CFString).rawValue) -> '\(str(area, "AXValue"))'")
    print("   set selected text \(AXUIElementSetAttributeValue(area, "AXSelectedText" as CFString, " two" as CFString).rawValue) -> '\(str(area, "AXValue"))'")
    nap(1); w.end("TextEdit typed by value")
    w = Watch()
    print("   focus \(AXUIElementSetAttributeValue(area, "AXFocused" as CFString, kCFBooleanTrue).rawValue)")
    for (k, u) in [(UInt16(7), "x"), (UInt16(36), "\r"), (UInt16(51), "\u{8}")] { for d in [true, false] { let e = CGEvent(keyboardEventSource: nil, virtualKey: k, keyDown: d)!; if k == 7 { var c = Array(u.utf16); e.keyboardSetUnicodeString(stringLength: 1, unicodeString: &c) }; e.postToPid(p); nap(0.05) } ; nap(0.5); print("   key \(k) -> \(str(area, "AXValue").debugDescription)") }
    for d in [true, false] { let e = CGEvent(keyboardEventSource: nil, virtualKey: 0, keyDown: d)!; e.flags = .maskCommand; e.postToPid(p); nap(0.05) }
    nap(0.5); print("   cmd+A -> selected \(str(area, "AXSelectedText").debugDescription)")
    w.end("TextEdit keys by CGEventPostToPid")
    if let win = windows(p).first {
        for e in all(win) where ["AXCheckBox", "AXPopUpButton", "AXMenuButton", "AXButton"].contains(str(e, "AXRole")) && !["AXCloseButton", "AXFullScreenButton", "AXZoomButton", "AXMinimizeButton"].contains(str(e, "AXSubrole")) {
            let w = Watch(), s = say(e); let r = press(e); nap(1)
            let pop = windows(p).count, menuOpen = kids(e).map { str($0, "AXRole") }
            w.end("TextEdit press \(s) = \(r), windows \(pop), children \(menuOpen), now \(say(e))")
            if !menuOpen.isEmpty { let c = Watch(); kids(e).forEach { _ = press($0, "AXCancel") }; nap(0.5); c.end("   cancel its menu") }
        }
    }
    for path in [["Format", "Font", "Show Fonts"], ["File", "Save"], ["File", "Open"], ["TextEdit", "Settings"], ["TextEdit", "About"], ["File", "Print"]] {
        let w = Watch(); let r = menu(p, path).map { press($0) } ?? -1; nap(3)
        windows(p).forEach { x in print("   \(say(x)) sheets \(all(x).filter { str($0, "AXRole") == "AXSheet" }.count) elements \(all(x).count)") }
        w.end("TextEdit menu \(path) = \(r), hidden \(hiddenAX(p))")
        for x in windows(p) { for s in all(x) where str(s, "AXTitle") == "Cancel" { _ = press(s) } }
        nap(1)
    }
    if let m = menu(p, ["File"]) { let w = Watch(); let r = press(m); nap(1); w.end("TextEdit press the menu title File = \(r)"); let c = Watch(); _ = kids(m).map { press($0, "AXCancel") }; nap(0.5); c.end("   cancel") }
    w = Watch()
    for x in windows(p) { if let b = get(x, "AXCloseButton") { print("   close button \(press(b as! El))") } }
    nap(2); windows(p).forEach { x in print("   left: \(say(x)) sheets \(all(x).filter { str($0, "AXRole") == "AXSheet" }.count)") }
    w.end("TextEdit close with unsaved text, hidden \(hiddenAX(p))")
    w = Watch(); print("   terminate() \(a.terminate())"); nap(3); w.end("TextEdit terminate() with unsaved text, ended \(kill(p, 0) != 0), hidden \(hiddenAX(p))")
    gone(a)
}

func calculator() {
    let w = Watch(); guard let a = launch("/System/Applications/Calculator.app") else { w.end("no Calculator"); return }
    let p = a.processIdentifier; nap(5)
    let b = windows(p).flatMap { all($0) }.filter { str($0, "AXRole") == "AXButton" }
    func hit(_ d: String) { if let x = b.first(where: { str($0, "AXDescription") == d || str($0, "AXTitle") == d || str($0, "AXIdentifier") == d }) { print("   \(d) \(press(x))") } else { print("   no \(d)") }; nap(0.2) }
    print("   buttons \(b.prefix(8).map { say($0) + " id=" + str($0, "AXIdentifier") })")
    for (d, i) in [("7", "Seven"), ("Multiply", "Multiply"), ("6", "Six"), ("Equals", "Equals")] { if b.contains(where: { str($0, "AXDescription") == d }) { hit(d) } else { hit(i) } }
    nap(1)
    print("   texts \(windows(p).flatMap { all($0) }.filter { str($0, "AXRole") == "AXStaticText" }.map { str($0, "AXValue") })")
    w.end("Calculator 7x6"); gone(a)
}

// Every plain button once: does one of them bring something up?
func pressAll(_ path: String) {
    let n = (path as NSString).lastPathComponent
    guard let a = launch(path) else { print("-- \(n) did not start"); return }
    let p = a.processIdentifier; nap(6)
    var pressed = 0, leaks = 0
    for role in ["AXButton", "AXCheckBox", "AXRadioButton", "AXRow", "AXCell", "AXLink"] {
        for e in windows(p).flatMap({ all($0) }).filter({ str($0, "AXRole") == role && !["AXCloseButton", "AXFullScreenButton", "AXZoomButton", "AXMinimizeButton"].contains(str($0, "AXSubrole")) }).prefix(20) {
            let s = say(e), w = Watch(); let r = press(e); nap(0.7)
            if r == 0 { pressed += 1 }
            if w.seen.values.contains(where: { $0.alpha > 0 }) || !w.fronts.isEmpty { leaks += 1; w.end("\(n) press \(s) = \(r), hidden \(hiddenAX(p))") } else { w.on = false }
            if kill(p, 0) != 0 { print("   \(n) ended after \(s)"); return }
        }
    }
    print("-- \(n): \(pressed) presses, \(leaks) brought something up"); gone(a)
}

func takeover() {
    let te = "/System/Applications/TextEdit.app"
    guard let a = launch(te) else { return }
    nap(3)
    let w = Watch(); let t = Process(); t.executableURL = URL(fileURLWithPath: "/usr/bin/open"); t.arguments = ["-a", te]; try! t.run(); t.waitUntilExit(); nap(3)
    let all = NSWorkspace.shared.runningApplications.filter { $0.bundleIdentifier == "com.apple.TextEdit" }.map { "\($0.processIdentifier) hidden \(hiddenAX($0.processIdentifier))" }
    w.end("the user opens TextEdit while ours (\(a.processIdentifier)) is hidden: \(all)")
    NSWorkspace.shared.runningApplications.filter { $0.bundleIdentifier == "com.apple.TextEdit" }.forEach(gone)
}

func main2() {
    let dir = CommandLine.arguments[1]; victimFile = dir + "/victim.txt"
    print("trusted \(AXIsProcessTrusted()), \(ProcessInfo.processInfo.operatingSystemVersionString), screens \(NSScreen.screens.map { $0.frame })")
    guard AXIsProcessTrusted() else { print("NOT TRUSTED"); exit(2) }
    print("on screen: \(Set(Watch.list().map { ($0["kCGWindowOwnerName"] as? String ?? "?") + " " + String($0["kCGWindowLayer"] as! Int) }).sorted())")
    guard let v = launch(dir + "/Victim.app", hidden: false, args: ["victim", victimFile]) else { print("no victim"); exit(3) }
    nap(2); print("front \(name(front())), \(victim())")
    // The sampler must see a normal start, or its silence means nothing.
    var w = Watch(); let c = launch("/System/Applications/TextEdit.app", hidden: false); nap(4); w.end("CONTROL: TextEdit in the open"); if let c { gone(c) }
    v.activate(options: []); nap(1); print("front \(name(front())), \(victim())")
    for mode in ["plain", "policy", "activate", "regardless", "unhide", "level", "status", "nohide", "late", "menu", "popover", "modal"] {
        w = Watch(); let a = launch(dir + "/Loud.app", args: [mode, "-"]); nap(mode == "late" ? 9 : 4)
        let h = a.map { hiddenAX($0.processIdentifier) } ?? "?"
        w.end("a program that shows itself: \(mode), started \(a != nil), hidden \(h)"); if let a { gone(a) }
        v.activate(options: []); nap(0.5)
    }
    for i in 1...5 {
        w = Watch(); let a = launch("/System/Applications/Music.app"); let t = now()
        // How short can it get: ended as soon as its first window is seen.
        while let a, now() - t < 10000 { if Watch.list().contains(where: { $0["kCGWindowOwnerPID"] as? pid_t == a.processIdentifier }) { kill(a.processIdentifier, SIGKILL); break }; usleep(1000) }
        nap(1); w.end("Music ended at first sight, round \(i)"); if let a { gone(a) }
    }
    takeover(); v.activate(options: []); nap(0.5)
    for i in 1...3 { print("round \(i)"); for n in ["Music", "TV", "Podcasts", "Books", "News", "Stocks", "Home", "Voice Memos", "App Store", "Shortcuts", "Photo Booth", "Weather", "Clock", "FaceTime", "Messages", "Image Playground", "Journal", "QuickTime Player", "Utilities/Disk Utility"] where i == 1 || n == "Music" { appTest("/System/Applications/\(n).app"); v.activate(options: []) } }
    for n in ["Calculator", "Stickies", "Notes", "Reminders", "Chess", "Dictionary", "Font Book", "Calendar", "Contacts", "Photos", "Maps", "Freeform", "Mail"] { pressAll("/System/Applications/\(n).app"); v.activate(options: []) }
    for n in ["Google Chrome", "Firefox", "Microsoft Edge"] { let t = Process(); t.executableURL = URL(fileURLWithPath: "/usr/bin/xattr"); t.arguments = ["-l", "/Applications/\(n).app"]; try! t.run(); t.waitUntilExit(); appTest("/Applications/\(n).app") }
    print("END \(victim())"); exit(0)
}
Thread.detachNewThread(main2)
RunLoop.main.run()
