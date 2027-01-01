// Programs on a Mac, through the Accessibility interface. macOS has no second desktop, so a program is started hidden and in the
// background and worked from there. That keeps most programs off the screen, not all: see MAY_SHOW. What the tests on a Mac
// showed is in .github/mac-probe. Nothing here sends a key press or a click, and nothing touches the clipboard.
use std::collections::HashSet;
use std::ffi::{CString, c_char, c_void};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::ptr::null;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{LazyLock, Mutex, MutexGuard, mpsc};
use std::time::{Duration, Instant};

use block2::RcBlock;
use objc2_app_kit::{NSRunningApplication, NSWorkspace, NSWorkspaceOpenConfiguration};
use objc2_foundation::{NSArray, NSBundle, NSError, NSString, NSURL};
use serde_json::{Value, json};

use super::apps::common::*;
use super::{Did, gate};

// The owner's choice (2027-01-01): on a Mac a program's window may show until this was tried on a real one. false is the strict
// rule of Windows: a program seen on the screen is ended at once and refused from then on. Ended at first sight, its window was
// still seen for a moment in 3 of 5 tries.
const MAY_SHOW: bool = true;

pub const FLAG: &str = "--agent-space";
const NO_KEYS: &str = "Keys, clicks and pictures do not work with programs on a Mac. Use app.look, then press a button or a menu item, or type into a field.";
const NO_TRUST: &str = "Monk AI is not allowed to use other programs yet. The user has to allow Monk AI in System Settings > Privacy & Security > Accessibility first.";
const CLIPBOARD: &str = "Copy and paste are closed to jobs, because the clipboard is yours. Type the text instead.";

// ---- The system's own functions

type Ref = *const c_void;
#[repr(C)]
#[derive(Clone, Copy)]
struct CFRange {
    at: isize,
    len: isize,
}

#[cfg_attr(target_os = "macos", link(name = "CoreFoundation", kind = "framework"))]
unsafe extern "C" {
    static kCFBooleanTrue: Ref;
    static kCFBooleanFalse: Ref;
    static kCFTypeDictionaryKeyCallBacks: u8;
    static kCFTypeDictionaryValueCallBacks: u8;
    fn CFRetain(x: Ref) -> Ref;
    fn CFRelease(x: Ref);
    fn CFEqual(a: Ref, b: Ref) -> u8;
    fn CFGetTypeID(x: Ref) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFStringCreateWithBytes(alloc: Ref, bytes: *const u8, len: isize, encoding: u32, external: u8) -> Ref;
    fn CFStringGetLength(s: Ref) -> isize;
    fn CFStringGetCharacters(s: Ref, range: CFRange, out: *mut u16);
    fn CFArrayGetTypeID() -> usize;
    fn CFArrayGetCount(a: Ref) -> isize;
    fn CFArrayGetValueAtIndex(a: Ref, i: isize) -> Ref;
    fn CFBooleanGetTypeID() -> usize;
    fn CFBooleanGetValue(b: Ref) -> u8;
    fn CFNumberGetTypeID() -> usize;
    fn CFNumberGetValue(n: Ref, kind: isize, out: *mut c_void) -> u8;
    fn CFDictionaryCreate(alloc: Ref, keys: *const Ref, values: *const Ref, n: isize, key_calls: *const u8, value_calls: *const u8) -> Ref;
    fn CFDictionaryGetValue(d: Ref, key: Ref) -> Ref;
}
#[cfg_attr(target_os = "macos", link(name = "ApplicationServices", kind = "framework"))]
unsafe extern "C" {
    static kAXTrustedCheckOptionPrompt: Ref;
    fn AXIsProcessTrustedWithOptions(options: Ref) -> u8;
    fn AXUIElementCreateApplication(pid: i32) -> Ref;
    fn AXUIElementCreateSystemWide() -> Ref;
    fn AXUIElementCopyAttributeValue(el: Ref, name: Ref, out: *mut Ref) -> i32;
    fn AXUIElementIsAttributeSettable(el: Ref, name: Ref, out: *mut u8) -> i32;
    fn AXUIElementSetAttributeValue(el: Ref, name: Ref, value: Ref) -> i32;
    fn AXUIElementCopyActionNames(el: Ref, out: *mut Ref) -> i32;
    fn AXUIElementPerformAction(el: Ref, name: Ref) -> i32;
    fn AXUIElementSetMessagingTimeout(el: Ref, seconds: f32) -> i32;
    fn AXUIElementGetPid(el: Ref, out: *mut i32) -> i32;
    fn CGWindowListCopyWindowInfo(option: u32, relative: u32) -> Ref;
}
unsafe extern "C" {
    fn kill(pid: i32, signal: i32) -> i32;
    fn getxattr(path: *const c_char, name: *const c_char, out: *mut c_void, size: usize, position: u32, options: i32) -> isize;
}
const SIGKILL: i32 = 9;
const SIGTERM: i32 = 15;
// kAXErrorAttributeUnsupported and kAXErrorNoValue: the element simply does not have it.
const WITHOUT: [i32; 2] = [-25205, -25212];

// One object of the system, kept for as long as this is.
struct Cf(Ref);
// CoreFoundation counts references safely across threads, and the Accessibility functions may be called from any thread.
unsafe impl Send for Cf {}
impl Cf {
    // From a function with Create or Copy in its name.
    fn own(r: Ref) -> Option<Cf> {
        (!r.is_null()).then_some(Cf(r))
    }
    fn borrow(r: Ref) -> Option<Cf> {
        if r.is_null() { None } else { Cf::own(unsafe { CFRetain(r) }) }
    }
    fn text(s: &str) -> Cf {
        Cf(unsafe { CFStringCreateWithBytes(null(), s.as_ptr(), s.len() as isize, 0x0800_0100, 0) })
    }
    fn is(&self, kind: unsafe extern "C" fn() -> usize) -> bool {
        unsafe { CFGetTypeID(self.0) == kind() }
    }
    fn string(&self) -> Option<String> {
        if !self.is(CFStringGetTypeID) {
            return None;
        }
        let len = unsafe { CFStringGetLength(self.0) };
        let mut b = vec![0u16; len as usize];
        unsafe { CFStringGetCharacters(self.0, CFRange { at: 0, len }, b.as_mut_ptr()) };
        Some(String::from_utf16_lossy(&b))
    }
    fn number(&self) -> Option<f64> {
        if self.is(CFBooleanGetTypeID) {
            return Some(unsafe { CFBooleanGetValue(self.0) } as f64);
        }
        let mut n = 0f64;
        // 13 = kCFNumberDoubleType
        (self.is(CFNumberGetTypeID) && unsafe { CFNumberGetValue(self.0, 13, (&raw mut n).cast()) } != 0).then_some(n)
    }
    fn list(&self) -> Vec<Cf> {
        if !self.is(CFArrayGetTypeID) {
            return vec![];
        }
        (0..unsafe { CFArrayGetCount(self.0) }).filter_map(|i| Cf::borrow(unsafe { CFArrayGetValueAtIndex(self.0, i) })).collect()
    }
}
impl Clone for Cf {
    fn clone(&self) -> Cf {
        Cf(unsafe { CFRetain(self.0) })
    }
}
impl Drop for Cf {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0) };
    }
}
impl PartialEq for Cf {
    fn eq(&self, other: &Cf) -> bool {
        unsafe { CFEqual(self.0, other.0) != 0 }
    }
}

fn read(el: &Cf, name: &str) -> Result<Option<Cf>, i32> {
    let mut v: Ref = null();
    match unsafe { AXUIElementCopyAttributeValue(el.0, Cf::text(name).0, &mut v) } {
        0 => Ok(Cf::own(v)),
        e if WITHOUT.contains(&e) => Ok(None),
        e => Err(e),
    }
}
fn attr(el: &Cf, name: &str) -> Option<Cf> {
    read(el, name).ok().flatten()
}
fn string(el: &Cf, name: &str) -> String {
    attr(el, name).and_then(|v| v.string()).unwrap_or_default()
}
fn yes(el: &Cf, name: &str) -> Option<bool> {
    attr(el, name).and_then(|v| v.number()).map(|n| n != 0.0)
}
fn kids(el: &Cf) -> Vec<Cf> {
    attr(el, "AXChildren").map(|v| v.list()).unwrap_or_default()
}
fn settable(el: &Cf, name: &str) -> bool {
    let mut b = 0;
    unsafe { AXUIElementIsAttributeSettable(el.0, Cf::text(name).0, &mut b) == 0 && b != 0 }
}
fn set(el: &Cf, name: &str, value: Ref) -> i32 {
    unsafe { AXUIElementSetAttributeValue(el.0, Cf::text(name).0, value) }
}
fn perform(el: &Cf, action: &str) -> i32 {
    unsafe { AXUIElementPerformAction(el.0, Cf::text(action).0) }
}
fn can_press(el: &Cf) -> bool {
    let mut v: Ref = null();
    unsafe { AXUIElementCopyActionNames(el.0, &mut v) };
    Cf::own(v).is_some_and(|v| v.list().iter().any(|a| a.string().as_deref() == Some("AXPress")))
}
fn program(pid: i32) -> Option<Cf> {
    Cf::own(unsafe { AXUIElementCreateApplication(pid) })
}

// The program that has the keyboard.
fn front() -> i32 {
    let mut pid = 0;
    if let Some(app) = Cf::own(unsafe { AXUIElementCreateSystemWide() }).and_then(|s| attr(&s, "AXFocusedApplication")) {
        unsafe { AXUIElementGetPid(app.0, &mut pid) };
    }
    pid
}
// None: the program does not say.
fn hidden(pid: i32) -> Option<bool> {
    program(pid).and_then(|a| yes(&a, "AXHidden"))
}

fn trusted() -> Res<()> {
    static ASKED: AtomicBool = AtomicBool::new(false);
    unsafe {
        // The system's own question comes up once at most, then the sentence alone.
        let ask = if ASKED.swap(true, SeqCst) { kCFBooleanFalse } else { kCFBooleanTrue };
        let options = Cf::own(CFDictionaryCreate(null(), &kAXTrustedCheckOptionPrompt, &ask, 1, &raw const kCFTypeDictionaryKeyCallBacks, &raw const kCFTypeDictionaryValueCallBacks));
        if AXIsProcessTrustedWithOptions(options.as_ref().map_or(null(), |o| o.0)) == 0 {
            return Err(NO_TRUST.into());
        }
        // For every call of this process, so a hung program cannot hold a job.
        if let Some(all) = Cf::own(AXUIElementCreateSystemWide()) {
            AXUIElementSetMessagingTimeout(all.0, 3.0);
        }
    }
    Ok(())
}

// ---- The programs of the jobs

#[derive(Clone)]
struct Ours {
    pid: i32,
    // With the start time a number that the system gave to another process later is not taken for this one.
    since: u64,
    name: String,
    exe: String,
    file: String,
    // How the last step left it: hidden, and in front.
    left: (bool, bool),
}
impl Ours {
    // Hidden before and not any more, or in front now: the user took it over, such as by a click in the Dock. From then on it
    // is theirs, and it is not closed at the end either.
    fn taken_over(&self) -> bool {
        (self.left.0 && hidden(self.pid) == Some(false)) || (!self.left.1 && front() == self.pid)
    }
}
// A window keeps its number for as long as it is open, and so does each element in it.
struct Seen {
    id: isize,
    pid: i32,
    el: Cf,
    items: Vec<Item>,
}
#[derive(Clone)]
struct Item {
    el: Cf,
    name: String,
    kind: String,
    // For a menu item: the menus it is in.
    path: Option<Vec<String>>,
}
#[derive(Default)]
struct State {
    ours: Vec<Ours>,
    windows: Vec<Seen>,
    last: isize,
    watcher: Option<Child>,
    // Programs that came up on the screen while that is not allowed.
    shy: HashSet<String>,
}
static STATE: LazyLock<Mutex<State>> = LazyLock::new(Default::default);
// Never held while a program is asked something.
fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

fn start_of(pid: i32) -> Option<u64> {
    let id = sysinfo::Pid::from_u32(u32::try_from(pid).ok()?);
    let mut s = sysinfo::System::new();
    s.refresh_processes_specifics(sysinfo::ProcessesToUpdate::Some(&[id]), true, sysinfo::ProcessRefreshKind::nothing());
    s.process(id).map(|p| p.start_time())
}
fn alive(pid: i32, since: u64) -> bool {
    start_of(pid) == Some(since)
}

#[cfg(not(test))]
fn watcher_args() -> Vec<&'static str> {
    vec![FLAG]
}
#[cfg(test)]
fn watcher_args() -> Vec<&'static str> {
    vec!["--ignored", "--exact", "agent::mac::tests::the_helper_itself", "--nocapture"]
}

impl State {
    // Tells the watcher what to end when Monk AI is gone, also when Monk AI was killed.
    fn tell(&mut self) {
        let line = format!("{}\n", json!(self.ours.iter().map(|o| (o.pid, o.since)).collect::<Vec<_>>()));
        for _ in 0..2 {
            if self.watcher.is_none() {
                self.watcher = std::env::current_exe().ok().and_then(|exe| Command::new(exe).args(watcher_args()).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().ok());
            }
            if self.watcher.as_mut().and_then(|w| w.stdin.as_mut()).is_some_and(|i| i.write_all(line.as_bytes()).is_ok()) {
                return;
            }
            self.watcher = None;
        }
    }
    fn forget(&mut self, pid: i32) {
        self.ours.retain(|o| o.pid != pid);
        self.windows.retain(|w| w.pid != pid);
        self.tell();
    }
}

// The watcher: a second copy of Monk AI without a window.
pub fn serve() {
    let mut last: Vec<(i32, u64)> = vec![];
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        if let Ok(v) = serde_json::from_str(&line) {
            last = v;
        }
    }
    for (pid, _) in last.into_iter().filter(|&(p, s)| alive(p, s)) {
        // One the user can see may hold work of theirs by now: it is asked to quit and can ask back. One that nobody can see
        // must not stay behind.
        match NSRunningApplication::runningApplicationWithProcessIdentifier(pid) {
            Some(app) if !app.isHidden() => drop(app.terminate()),
            _ => drop(unsafe { kill(pid, SIGKILL) }),
        }
    }
}

fn ours() -> Vec<Ours> {
    let all = state().ours.clone();
    for o in all.iter().filter(|o| !alive(o.pid, o.since)) {
        state().forget(o.pid);
    }
    state().ours.clone()
}

// ---- Windows

struct Win {
    id: isize,
    pid: i32,
    el: Cf,
    exe: String,
    title: String,
}

fn windows(pid: i32) -> Res<Vec<Cf>> {
    let fail = || "The program is not answering.".to_string();
    Ok(read(&program(pid).ok_or_else(fail)?, "AXWindows").map_err(|_| fail())?.map(|v| v.list()).unwrap_or_default())
}
fn title_of(el: &Cf, name: &str) -> String {
    [string(el, "AXTitle"), string(el, "AXDescription"), name.to_string()].into_iter().find(|t| !t.trim().is_empty()).unwrap_or_default()
}
fn id_of(pid: i32, el: &Cf) -> isize {
    let mut s = state();
    if let Some(w) = s.windows.iter().find(|w| w.pid == pid && w.el == *el) {
        return w.id;
    }
    s.last += 1;
    let id = s.last;
    s.windows.push(Seen { id, pid, el: el.clone(), items: vec![] });
    id
}
fn open_windows(o: &Ours) -> Vec<(isize, String)> {
    windows(o.pid).unwrap_or_default().iter().map(|w| (id_of(o.pid, w), title_of(w, &o.name))).collect()
}

fn taken(name: &str) -> String {
    format!("The user has {name} open. Jobs only use it after the user closes it, so nothing gets in their way.")
}

fn window(args: &Value) -> Res<Win> {
    let none = || "That window is not open. Use apps.list.".to_string();
    let id = num(args, "window")? as isize;
    let (pid, el) = state().windows.iter().find(|w| w.id == id).map(|w| (w.pid, w.el.clone())).ok_or_else(none)?;
    let o = ours().into_iter().find(|o| o.pid == pid).ok_or_else(none)?;
    if o.taken_over() {
        state().forget(pid);
        return Err(taken(&o.name));
    }
    if !windows(pid)?.contains(&el) {
        return Err(none());
    }
    Ok(Win { id, pid, title: title_of(&el, &o.name), el, exe: o.exe })
}

// The window of a call that is about to do something: checked once more, right here.
fn open_window(args: &Value) -> Res<Win> {
    let w = window(args)?;
    match gate::closed_app(&w.exe, &w.title, &[]) {
        Some(why) => Err(why.into()),
        None => Ok(w),
    }
}

// A window that asks something, or that opens or saves a file. If in doubt it is one: then the user is asked.
fn dialog(w: &Cf) -> bool {
    yes(w, "AXModal") == Some(true) || string(w, "AXIdentifier").contains("panel") || ["AXDefaultButton", "AXCancelButton"].iter().any(|a| attr(w, a).is_some()) || kids(w).iter().any(|k| string(k, "AXRole") == "AXSheet")
}

// On the screen, by the system's list: a program can draw its windows and still say that it is hidden.
fn on_screen(pid: i32) -> bool {
    let (owner, alpha) = (Cf::text("kCGWindowOwnerPID"), Cf::text("kCGWindowAlpha"));
    // 1 = kCGWindowListOptionOnScreenOnly
    let all = Cf::own(unsafe { CGWindowListCopyWindowInfo(1, 0) }).map(|l| l.list()).unwrap_or_default();
    let n = |w: &Cf, k: &Cf| Cf::borrow(unsafe { CFDictionaryGetValue(w.0, k.0) }).and_then(|v| v.number());
    all.iter().any(|w| n(w, &owner) == Some(pid as f64) && n(w, &alpha) != Some(0.0))
}

// A program that came forward by itself goes back, which also gives the keyboard back to the user's program.
fn keep_back(pid: i32, was_hidden: bool) -> Res<()> {
    if !MAY_SHOW && on_screen(pid) {
        unsafe { kill(pid, SIGKILL) };
        let exe = state().ours.iter().find(|o| o.pid == pid).map(|o| o.exe.to_lowercase());
        state().shy.extend(exe);
        state().forget(pid);
        return Err("That came up on your screen instead of in the background, so Monk AI closed it again. Do it another way.".into());
    }
    if was_hidden && hidden(pid) == Some(false) {
        if let Some(a) = program(pid) {
            set(&a, "AXHidden", unsafe { kCFBooleanTrue });
        }
    }
    Ok(())
}
// The end of a step: whatever is different at the next one was the user.
fn leave(pid: i32) {
    let now = (hidden(pid) == Some(true), front() == pid);
    if let Some(o) = state().ours.iter_mut().find(|o| o.pid == pid) {
        o.left = now;
    }
}

// ---- What a window offers

struct Part {
    el: Cf,
    // The real, whole name: the gate judges this, so it is never shortened.
    name: String,
    kind: String,
    usable: bool,
    line: String,
    path: Option<Vec<String>>,
}
impl Entry for Part {
    fn usable(&self) -> bool {
        self.usable
    }
    fn line(&self) -> &str {
        &self.line
    }
}

// The words inside an element, for rows and buttons that have no name of their own.
fn words_in(el: &Cf, depth: usize, out: &mut Vec<String>) {
    for k in kids(el) {
        if out.len() >= 3 {
            return;
        }
        let secret = read(&k, "AXSubrole").map_or(true, |s| s.and_then(|s| s.string()).as_deref() == Some("AXSecureTextField"));
        if !secret && ["AXStaticText", "AXTextField"].contains(&string(&k, "AXRole").as_str()) {
            out.extend(Some(string(&k, "AXValue")).filter(|t| !t.trim().is_empty()));
        } else if depth < 3 {
            words_in(&k, depth + 1, out);
        }
    }
}

// What an element is, and whether its children are still to be read.
fn describe(el: &Cf) -> (Vec<Part>, bool) {
    let (role, sub) = match (read(el, "AXRole"), read(el, "AXSubrole")) {
        (Ok(Some(r)), Ok(s)) => (r.string().unwrap_or_default(), s.and_then(|s| s.string()).unwrap_or_default()),
        // If it cannot be told what it is, it could be a password box.
        _ => return (vec![], false),
    };
    let (kind, word) = match (role.as_str(), sub.as_str()) {
        // These put the window on the screen.
        (_, "AXFullScreenButton" | "AXZoomButton" | "AXMinimizeButton") => return (vec![], false),
        (_, "AXSecureTextField") => ("password", "password field"),
        ("AXRadioButton", "AXTabButton") => ("tabitem", "tab"),
        ("AXButton" | "AXDisclosureTriangle", _) => ("button", "button"),
        ("AXPopUpButton" | "AXMenuButton", _) => ("menu", "drop-down"),
        ("AXCheckBox", _) => ("checkbox", "checkbox"),
        ("AXRadioButton", _) => ("radiobutton", "radio button"),
        ("AXComboBox", _) => ("combobox", "drop-down"),
        ("AXTextField", _) => ("edit", "field"),
        ("AXTextArea", _) => ("document", "document"),
        ("AXLink", _) => ("hyperlink", "link"),
        ("AXRow", "AXOutlineRow") => ("treeitem", "tree item"),
        ("AXRow", _) => ("listitem", "list item"),
        ("AXSlider", _) => ("slider", "slider"),
        ("AXStaticText" | "AXHeading", _) => ("text", ""),
        ("AXImage" | "AXCell" | "AXGroup", _) if !title_of(el, "").is_empty() && can_press(el) => ("button", "button"),
        ("AXMenu" | "AXScrollBar" | "AXRuler", _) => return (vec![], false),
        _ => return (vec![], true),
    };
    let deeper = matches!(role.as_str(), "AXRow" | "AXCell" | "AXGroup" | "AXHeading");
    if yes(el, "AXEnabled") == Some(false) {
        return (vec![], false);
    }
    let mut name = title_of(el, "");
    if name.is_empty() {
        name = attr(el, "AXTitleUIElement").map(|t| [string(&t, "AXValue"), string(&t, "AXTitle")].concat()).unwrap_or_default();
    }
    if name.is_empty() && sub == "AXCloseButton" {
        name = "Close".into();
    }
    if name.is_empty() && matches!(kind, "button" | "hyperlink" | "listitem" | "treeitem" | "checkbox" | "radiobutton" | "tabitem") {
        let mut w = vec![];
        words_in(el, 0, &mut w);
        name = w.join(", ");
    }
    if name.is_empty() {
        name = [string(el, "AXPlaceholderValue"), string(el, "AXHelp")].into_iter().find(|t| !t.trim().is_empty()).unwrap_or_default();
    }
    let part = |usable: bool, kind: &str, line: String| Part { el: el.clone(), name: name.clone(), kind: kind.into(), usable, line, path: None };
    if kind == "text" {
        let text = Some(string(el, "AXValue")).filter(|v| !v.trim().is_empty()).unwrap_or_else(|| name.clone());
        return (if text.trim().is_empty() { vec![] } else { vec![part(false, kind, format!("\"{}\"", tidy(&text, 300)))] }, deeper);
    }
    let label = if name.trim().is_empty() { String::new() } else { format!(" \"{}\"", tidy(&name, 80)) };
    if kind == "password" {
        return (vec![part(true, kind, format!("password field{label} (closed)"))], false);
    }
    let value = attr(el, "AXValue");
    let mut line = format!("{word}{label}");
    match kind {
        "checkbox" => {
            line += match value.as_ref().and_then(|v| v.number()) {
                Some(0.0) => " (off)",
                Some(1.0) => " (on)",
                Some(_) => " (mixed)",
                None => "",
            };
        }
        "radiobutton" | "tabitem" if value.as_ref().and_then(|v| v.number()) == Some(1.0) => line += " (selected)",
        "listitem" | "treeitem" if yes(el, "AXSelected") == Some(true) => line += " (selected)",
        "edit" | "combobox" | "menu" => {
            if let Some(v) = value.as_ref().and_then(|v| v.string()) {
                line += &format!(" = \"{}\"", tidy(&v, 200));
            }
        }
        "document" => {
            let text: String = value.as_ref().and_then(|v| v.string()).unwrap_or_default().chars().take(TEXT_MAX).collect();
            let mut out = vec![part(settable(el, "AXValue"), kind, line)];
            out.extend(text.split(['\r', '\n']).filter(|l| !l.trim().is_empty()).map(|l| part(false, "text", format!("\"{}\"", tidy(l, 300)))));
            return (out, false);
        }
        _ => {}
    }
    // Its list would open on the screen and take the keyboard (seen each time in the tests), so it gets no number.
    (vec![part(kind != "menu", kind, line)], deeper)
}

// Everything in the window, in reading order.
// shortcut: one question to the program per fact, and at most 3000 elements; ask for several at once (AXUIElementCopyMultipleAttributeValues) if big windows turn out slow.
fn snapshot(c: &Call, w: &Cf) -> Res<Vec<Part>> {
    let (mut out, mut next, mut count) = (Vec::new(), vec![(w.clone(), 0)], 0);
    while let Some((el, depth)) = next.pop() {
        c.check()?;
        count += 1;
        if count > 3000 {
            break;
        }
        let deeper = if depth == 0 {
            true
        } else {
            let (parts, deeper) = describe(&el);
            out.extend(parts);
            deeper
        };
        if deeper && depth < 40 {
            next.extend(kids(&el).into_iter().rev().map(|k| (k, depth + 1)));
        }
    }
    Ok(out)
}

// The items of the menu bar work without opening their menu, so nothing comes up.
fn menus(c: &Call, pid: i32) -> Res<Vec<Part>> {
    let mut out = Vec::new();
    let bar = program(pid).and_then(|a| attr(&a, "AXMenuBar")).map(|b| kids(&b)).unwrap_or_default();
    // The first one is the Apple menu: it restarts the Mac and ends other programs.
    for (i, top) in bar.iter().enumerate().skip(1) {
        let mut next = vec![(top.clone(), vec![])];
        while let Some((el, path)) = next.pop() {
            c.check()?;
            let title = string(&el, "AXTitle");
            // One that holds a menu would open it on the screen, also while that menu is still empty.
            let inner: Vec<Cf> = kids(&el).into_iter().filter(|k| string(k, "AXRole") == "AXMenu").collect();
            if inner.is_empty() {
                out.extend(menu_item(&el, &path));
                continue;
            }
            // In the program's own menu the only menu inside is Services, which hands things to other programs.
            if i == 1 && !path.is_empty() {
                continue;
            }
            let path: Vec<String> = path.into_iter().chain([title]).collect();
            next.extend(inner.iter().flat_map(kids).collect::<Vec<_>>().into_iter().rev().map(|k| (k, path.clone())));
        }
    }
    Ok(out)
}

fn menu_item(el: &Cf, path: &[String]) -> Option<Part> {
    let (title, id) = (string(el, "AXTitle"), string(el, "AXIdentifier"));
    // These move the windows of the user's programs, or fill the screen.
    let shows = ["hide:", "hideOtherApplications:", "unhideAllApplications:", "arrangeInFront:", "toggleFullScreen:"].contains(&id.as_str()) || ["Hide Others", "Show All", "Bring All to Front", "Enter Full Screen"].contains(&title.as_str());
    if string(el, "AXRole") != "AXMenuItem" || title.trim().is_empty() || path.is_empty() || shows || yes(el, "AXEnabled") == Some(false) {
        return None;
    }
    // The menu in the bar is only a heading; a menu inside it says what the item does, such as Share > Mail.
    let name = path[1..].iter().chain([&title]).cloned().collect::<Vec<_>>().join(" > ");
    let line = format!("menu item \"{}\" ({})", tidy(&name, 80), tidy(&path[0], 40));
    Some(Part { el: el.clone(), name, kind: "menuitem".into(), usable: true, line, path: Some(path.to_vec()) })
}

fn shown_line(w: &Win, p: &Part) -> String {
    if !p.usable {
        return p.line.clone();
    }
    let now = Item { el: p.el.clone(), name: p.name.clone(), kind: p.kind.clone(), path: p.path.clone() };
    let mut s = state();
    let Some(seen) = s.windows.iter_mut().find(|x| x.id == w.id) else { return p.line.clone() };
    let n = match seen.items.iter().position(|x| x.el == p.el) {
        Some(i) => {
            seen.items[i] = now;
            i + 1
        }
        None => {
            seen.items.push(now);
            seen.items.len()
        }
    };
    format!("{n} {}", p.line)
}

fn find(w: &Win, n: i64) -> Res<Part> {
    let item = usize::try_from(n - 1).ok().and_then(|i| state().windows.iter().find(|x| x.id == w.id)?.items.get(i).cloned());
    let Some(item) = item else { return Err("There is no such number. Use app.look on this window first.".into()) };
    let p = match &item.path {
        Some(_) if kids(&item.el).iter().any(|k| string(k, "AXRole") == "AXMenu") => None,
        Some(path) => menu_item(&item.el, path),
        None => describe(&item.el).0.into_iter().find(|p| p.usable),
    };
    let p = p.ok_or(GONE)?;
    // Lists reuse their rows: the number means what was shown under it, nothing else.
    if p.name != item.name || p.kind != item.kind {
        return Err("The window changed since it was looked at. Look again.".into());
    }
    Ok(p)
}

// The element asked about, if it is still what the user was shown.
fn same(w: &Win, args: &Value) -> Res<Part> {
    let p = find(w, num(args, "n")?)?;
    if args["name"].as_str() != Some(p.name.as_str()) || args["kind"].as_str() != Some(p.kind.as_str()) {
        return Err("The window changed since it was looked at. Look again.".into());
    }
    if p.kind == "password" {
        return Err("Password boxes are closed to jobs.".into());
    }
    // What it does, in every language.
    let id = string(&p.el, "AXIdentifier").to_lowercase();
    if ["copy:", "cut:"].contains(&id.as_str()) || id.starts_with("paste") {
        return Err(CLIPBOARD.into());
    }
    Ok(p)
}

// ---- The steps

pub fn facts(action: &str, args: &mut Value) -> Res<Option<(String, String)>> {
    let (action, mut a) = (action.to_string(), args.clone());
    let (a, app) = run(&|| false, 40, move |_| {
        let app = facts_here(&action, &mut a)?;
        Ok((a, app))
    })?;
    *args = a;
    Ok(Some(app))
}

fn facts_here(action: &str, args: &mut Value) -> Res<(String, String)> {
    if action == "app.open" {
        let apps = installed();
        let app = resolve(args["app"].as_str().unwrap_or(""), &apps)?;
        args["name"] = json!(app.name);
        args["file"] = json!(app.file);
        // Closed programs are the gate's to refuse, in its own words.
        if gate::closed_app(&app.exe, &app.name, &[]).is_none() {
            trusted()?;
            free(app)?;
        }
        return Ok((app.exe.clone(), app.name.clone()));
    }
    if ["app.key", "app.click", "app.picture"].contains(&action) {
        return Err(NO_KEYS.into());
    }
    trusted()?;
    let w = window(args)?;
    args["dialog"] = json!(dialog(&w.el));
    // A closed window is not read at all; the gate says why.
    if ["app.press", "app.type"].contains(&action) && gate::closed_app(&w.exe, &w.title, &[]).is_none() {
        let live = find(&w, num(args, "n")?)?;
        args["name"] = json!(live.name);
        args["kind"] = json!(live.kind);
    }
    Ok((w.exe, w.title))
}

pub fn go(action: &str, args: &Value, stop: &dyn Fn() -> bool) -> Res<Did> {
    let (action, a) = (action.to_string(), args.clone());
    run(stop, 40, move |c| match action.as_str() {
        "apps.list" => list(),
        "app.open" => open(c, &a),
        "app.look" => look(c, &a),
        "app.press" => press(c, &a),
        "app.type" => type_text(c, &a),
        "app.key" | "app.click" | "app.picture" => Err(NO_KEYS.into()),
        _ => Err("Jobs cannot do that.".into()),
    })
}

fn list() -> Res<Did> {
    let mut out = Vec::new();
    for o in ours() {
        out.extend(open_windows(&o).into_iter().filter(|(_, t)| gate::closed_app(&o.exe, t, &[]).is_none()).map(|(id, t)| format!("{id}, {}, {}", o.exe, tidy(&t, 120))));
    }
    Ok(Did { text: if out.is_empty() { "Jobs have no programs open yet. Open one with app.open.".into() } else { out.join("\n") }, outside: !out.is_empty(), ..Default::default() })
}

// ---- Opening programs

// Programs that are known by their id, so a closed one stays closed under another file name.
const KNOWN: [(&str, &str); 27] = [
    ("com.apple.terminal", "terminal"), ("com.googlecode.iterm2", "iterm"), ("dev.warp.", "warp"), ("net.kovidgoyal.kitty", "kitty"), ("org.alacritty", "alacritty"), ("com.mitchellh.ghostty", "ghostty"),
    ("com.microsoft.vscode", "visual studio code"), ("com.apple.dt.xcode", "xcode"), ("com.jetbrains.", "intellij idea"),
    ("com.apple.finder", "finder"), ("com.apple.keychainaccess", "keychain access"), ("com.apple.passwords", "passwords"), ("com.1password.", "1password"), ("com.agilebits.", "1password"), ("com.bitwarden.", "bitwarden"),
    ("com.apple.systempreferences", "system settings"), ("com.apple.scripteditor", "script editor"), ("com.apple.automator", "automator"), ("com.apple.shortcuts", "shortcuts"), ("com.apple.activitymonitor", "activity monitor"), ("com.apple.installer", "installer"),
    ("com.google.chrome", "google chrome"), ("com.microsoft.edgemac", "microsoft edge"), ("com.brave.browser", "brave browser"), ("org.mozilla.", "firefox"), ("com.apple.safari", "safari"), ("ai.monk.", "monk ai"),
];
fn exe_name(id: &str, file: &Path) -> String {
    let id = id.to_lowercase();
    KNOWN.iter().find(|(k, _)| id.starts_with(k)).map_or_else(|| file.file_stem().unwrap_or_default().to_string_lossy().to_string(), |(_, n)| n.to_string())
}

fn id_at(file: &Path) -> Option<String> {
    Some(NSBundle::bundleWithURL(&NSURL::fileURLWithPath(&NSString::from_str(file.to_str()?)))?.bundleIdentifier()?.to_string())
}

// shortcut: programs by the English name of their file; add the localized names if people on other languages miss them.
fn installed() -> Vec<App> {
    let dirs = [Some(PathBuf::from("/Applications")), Some(PathBuf::from("/System/Applications")), dirs::home_dir().map(|h| h.join("Applications"))];
    let inside = |d: &Path| std::fs::read_dir(d).into_iter().flatten().flatten().map(|f| f.path()).collect::<Vec<_>>();
    let is_app = |p: &Path| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("app"));
    let mut apps: Vec<App> = Vec::new();
    for p in dirs.iter().flatten().flat_map(|d| inside(d)).flat_map(|p| if is_app(&p) { vec![p] } else { inside(&p) }).filter(|p| is_app(p)) {
        let name = p.file_stem().unwrap_or_default().to_string_lossy().to_string();
        // A program without an id cannot be told apart from one the user has open.
        let Some(id) = id_at(&p) else { continue };
        if !apps.iter().any(|a| a.name.eq_ignore_ascii_case(&name)) {
            apps.push(App { exe: exe_name(&id, &p), name, file: p.to_string_lossy().into(), line: String::new() });
        }
    }
    apps
}

// Downloaded and never opened: the system then asks the user in a window of its own, in front of everything.
fn never_opened(file: &str) -> bool {
    let (Ok(path), mut b) = (CString::new(file), [0u8; 256]) else { return true };
    let n = unsafe { getxattr(path.as_ptr(), c"com.apple.quarantine".as_ptr(), b.as_mut_ptr().cast(), b.len(), 0, 0) };
    n > 0 && waits_for_user(&String::from_utf8_lossy(&b[..n as usize]))
}
// "0181;6b20d7cf;Safari;...": hexadecimal flags first, and 0x40 is the user's yes.
fn waits_for_user(mark: &str) -> bool {
    mark.split(';').next().and_then(|f| u32::from_str_radix(f, 16).ok()).is_none_or(|f| f & 0x40 == 0)
}

// A program that already runs for the user would show its new window there, or pull the job into the user's own.
fn free(app: &App) -> Res<()> {
    if state().shy.contains(&app.exe.to_lowercase()) {
        return Err(format!("{} only opens on the screen of the user, so jobs do not use it.", app.name));
    }
    if never_opened(&app.file) {
        return Err(format!("{} was never opened on this Mac, so it would ask the user first. The user has to open it once.", app.name));
    }
    let id = id_at(Path::new(&app.file)).ok_or("That program was not found.")?;
    let ours: Vec<i32> = ours().iter().map(|o| o.pid).collect();
    let all = NSRunningApplication::runningApplicationsWithBundleIdentifier(&NSString::from_str(&id));
    if all.to_vec().iter().any(|a| !a.isTerminated() && !ours.contains(&a.processIdentifier())) { Err(taken(&app.name)) } else { Ok(()) }
}

fn launch(app: &App, id: &str) -> Res<i32> {
    let how = NSWorkspaceOpenConfiguration::configuration();
    how.setActivates(false);
    how.setHides(true);
    how.setAddsToRecentItems(false);
    how.setCreatesNewApplicationInstance(true);
    how.setPromptsUserIfNeeded(false);
    // Without the windows the user had open in it the last time. Others than Apple's could take the words for files to open.
    if id.starts_with("com.apple.") {
        how.setArguments(&NSArray::from_retained_slice(&[NSString::from_str("-ApplePersistenceIgnoreState"), NSString::from_str("YES")]));
    }
    let (tx, rx) = mpsc::channel();
    let it = app.clone();
    // It is ours from here on, also when nobody waits for it any more.
    let done = RcBlock::new(move |a: *mut NSRunningApplication, _: *mut NSError| {
        let pid = unsafe { a.as_ref() }.map(|a| a.processIdentifier()).filter(|p| *p > 0);
        if let Some((pid, since)) = pid.and_then(|p| Some((p, start_of(p)?))) {
            let mut s = state();
            s.ours.push(Ours { pid, since, name: it.name.clone(), exe: it.exe.clone(), file: it.file.clone(), left: (true, false) });
            s.tell();
        }
        let _ = tx.send(pid);
    });
    NSWorkspace::sharedWorkspace().openApplicationAtURL_configuration_completionHandler(&NSURL::fileURLWithPath(&NSString::from_str(&app.file)), &how, Some(&done));
    rx.recv_timeout(Duration::from_secs(20)).ok().flatten().ok_or_else(|| format!("{} could not be started.", app.name))
}

fn open(c: &Call, args: &Value) -> Res<Did> {
    trusted()?;
    let t = |k: &str| args[k].as_str().unwrap_or("").to_string();
    let (name, file) = (t("name"), t("file"));
    if name.is_empty() || !file.to_lowercase().ends_with(".app") {
        return Err("That program was not found.".into());
    }
    let id = id_at(Path::new(&file)).ok_or("That program was not found.")?;
    let app = App { exe: exe_name(&id, Path::new(&file)), name: name.clone(), file, line: String::new() };
    if gate::closed_app(&app.exe, &app.name, &[]).is_some() {
        return Err("That program is closed to jobs.".into());
    }
    let open = ours().into_iter().find(|o| o.file == app.file);
    if let Some(o) = open.as_ref().filter(|o| o.taken_over()) {
        state().forget(o.pid);
        return Err(taken(&name));
    }
    free(&app)?;
    let pid = match &open {
        Some(o) => o.pid,
        None => {
            c.act()?;
            launch(&app, &id)?
        }
    };
    let start = Instant::now();
    let found = loop {
        if open.is_none() {
            keep_back(pid, true)?;
        }
        let first = ours().iter().find(|o| o.pid == pid).and_then(|o| open_windows(o).into_iter().next());
        if first.is_some() || start.elapsed() > Duration::from_secs(8) {
            break first;
        }
        c.sleep(100)?;
    };
    if open.is_none() {
        // Many come forward together with their first window.
        for _ in 0..20 {
            keep_back(pid, true)?;
            c.sleep(50)?;
        }
    }
    leave(pid);
    let Some((id, title)) = found else { return Ok(Did { text: format!("{name} was started, but no window showed up yet. Use apps.list."), ..Default::default() }) };
    if gate::closed_app(&app.exe, &title, &[]).is_some() {
        return Ok(Did { text: format!("{name} was opened, but its window is closed to jobs."), ..Default::default() });
    }
    let how = if open.is_some() { "It was already open." } else { "Opened." };
    done(format!("{how} Window {id}: {}", tidy(&title, 120)))
}

// A job is over. Each window is asked to close; the names of those that stay, such as for a question about saving.
pub fn close() -> Vec<String> {
    if state().ours.is_empty() {
        return vec![];
    }
    run(&|| false, 30, |_| {
        for o in ours() {
            if o.taken_over() {
                state().forget(o.pid);
                continue;
            }
            for w in windows(o.pid).unwrap_or_default() {
                if let Some(b) = attr(&w, "AXCloseButton") {
                    perform(&b, "AXPress");
                }
            }
        }
        let end = Instant::now() + Duration::from_secs(4);
        // One that does not answer counts as open: it may hold something that is not saved.
        let empty = |o: &Ours| windows(o.pid).is_ok_and(|w| w.is_empty());
        while !ours().iter().all(empty) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(100));
        }
        let mut left = Vec::new();
        for o in ours() {
            if empty(&o) {
                unsafe { kill(o.pid, SIGTERM) };
                state().forget(o.pid);
                continue;
            }
            let names: Vec<String> = open_windows(&o).into_iter().map(|(_, t)| tidy(&t, 80)).collect();
            left.extend(if names.is_empty() { vec![o.name] } else { names });
        }
        Ok(left)
    })
    .unwrap_or_default()
}

// ---- Looking, pressing, typing

fn done(text: String) -> Res<Did> {
    Ok(Did { text, outside: true, ..Default::default() })
}

fn look(c: &Call, args: &Value) -> Res<Did> {
    trusted()?;
    let w = open_window(args)?;
    let mut parts = snapshot(c, &w.el)?;
    // Some programs only build their list once somebody asks for it.
    if parts.iter().filter(|p| p.usable).count() < 3 {
        c.sleep(1000)?;
        parts = snapshot(c, &w.el)?;
    }
    parts.extend(menus(c, w.pid)?);
    let out = listing(&parts, args["find"].as_str().unwrap_or(""), |p| shown_line(&w, p));
    done(format!("Window {}: {}\n{out}", w.id, tidy(&w.title, 120)))
}

struct Before {
    lines: Vec<String>,
    windows: Vec<isize>,
    hidden: bool,
}
fn ids(pid: i32) -> Vec<(isize, String)> {
    ours().iter().find(|o| o.pid == pid).map(open_windows).unwrap_or_default()
}
fn before(c: &Call, w: &Win) -> Res<Before> {
    Ok(Before { lines: snapshot(c, &w.el)?.into_iter().map(|p| p.line).collect(), windows: ids(w.pid).into_iter().map(|x| x.0).collect(), hidden: hidden(w.pid) == Some(true) })
}

// Waits until the window holds still (3 s at most) and says what is different.
fn changes(c: &Call, w: &Win, old: &Before) -> Res<String> {
    let end = Instant::now() + Duration::from_secs(3);
    let (mut parts, mut last) = (Vec::new(), Vec::new());
    let closed = || windows(w.pid).is_ok_and(|all| !all.contains(&w.el));
    for round in 0.. {
        // Often, because a program that came forward has the keyboard until it is sent back.
        for _ in 0..6 {
            keep_back(w.pid, old.hidden)?;
            c.sleep(50)?;
        }
        if closed() {
            break;
        }
        parts = snapshot(c, &w.el)?;
        let lines: Vec<String> = parts.iter().map(|p| p.line.clone()).collect();
        let still = round > 0 && lines == last;
        last = lines;
        if still || Instant::now() > end {
            break;
        }
    }
    leave(w.pid);
    let new: Vec<(isize, String)> = ids(w.pid).into_iter().filter(|(id, t)| !old.windows.contains(id) && gate::closed_app(&w.exe, t, &[]).is_none()).collect();
    Ok(difference(&new, closed(), &old.lines, &last, |i| shown_line(w, &parts[i])))
}

fn press(c: &Call, args: &Value) -> Res<Did> {
    trusted()?;
    let w = open_window(args)?;
    let old = before(c, &w)?;
    let p = same(&w, args)?;
    let row = ["listitem", "treeitem"].contains(&p.kind.as_str()) && settable(&p.el, "AXSelected");
    if p.kind == "combobox" || !(row || can_press(&p.el)) {
        return Err("That item cannot be pressed this way. Look for a button or a menu item that does the same.".into());
    }
    c.act()?;
    let sure = if row { set(&p.el, "AXSelected", unsafe { kCFBooleanTrue }) } else { perform(&p.el, "AXPress") } == 0;
    let what = changes(c, &w, &old)?;
    done(if sure { what } else { format!("The program did not confirm the press.\n{what}") })
}

fn type_text(c: &Call, args: &Value) -> Res<Did> {
    trusted()?;
    let w = open_window(args)?;
    let text = args["text"].as_str().ok_or("Give the text to type.")?.replace("\r\n", "\n").replace('\r', "\n");
    let add = args["add"].as_bool().unwrap_or(args["add"] == "true");
    if text.chars().count() > TYPE_MAX || text.chars().any(|x| x.is_control() && x != '\n' && x != '\t') {
        return Err(format!("Type at most {TYPE_MAX} characters of plain text."));
    }
    let p = same(&w, args)?;
    if !["edit", "document", "combobox"].contains(&p.kind.as_str()) {
        return Err("That is not a field.".into());
    }
    if !settable(&p.el, "AXValue") {
        return Err("That field cannot be changed.".into());
    }
    if text.contains('\n') && p.kind != "document" {
        return Err("That field holds one line only, so text with a line break was not typed.".into());
    }
    let value = || attr(&p.el, "AXValue").and_then(|v| v.string());
    let want = if add { format!("{}{text}", plain(&value().unwrap_or_default())) } else { text };
    let was_hidden = hidden(w.pid) == Some(true);
    c.act()?;
    if set(&p.el, "AXValue", Cf::text(&want).0) != 0 {
        return Err("The program did not take that.".into());
    }
    c.sleep(250)?;
    keep_back(w.pid, was_hidden)?;
    leave(w.pid);
    done(typed(value(), &want))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Not a test: what the watcher starts as while testing.
    #[test]
    #[ignore]
    fn the_helper_itself() {
        if std::env::args().any(|a| a == "--exact") {
            serve();
        }
    }

    #[test]
    fn closed_programs_stay_closed_under_other_names() {
        for id in ["com.apple.Terminal", "com.googlecode.iterm2", "com.apple.finder", "com.1password.1password", "com.apple.systempreferences", "com.microsoft.VSCode", "ai.monk.desktop"] {
            let exe = exe_name(id, Path::new("/Applications/Notes Helper.app"));
            assert!(gate::closed_app(&exe, "x", &[]).is_some(), "{id}");
        }
        assert_eq!(exe_name("com.apple.TextEdit", Path::new("/System/Applications/TextEdit.app")), "TextEdit");
    }

    #[test]
    fn a_download_waits_for_the_user() {
        assert!(waits_for_user("0181;6b20d7cf;Homebrew;X"));
        assert!(!waits_for_user("01c1;6b20d7cf;Safari;X"));
        assert!(waits_for_user("?"));
    }

    // ---- Real programs. Needs the Accessibility permission. cargo test agent::mac -- --ignored --test-threads=1 --nocapture

    fn act(action: &str, mut args: Value) -> Res<String> {
        facts(action, &mut args)?;
        go(action, &args, &|| false).map(|d| d.text)
    }
    fn opened(name: &str) -> i64 {
        let t = act("app.open", json!({ "app": name })).unwrap();
        println!("{t}");
        t.split("Window ").nth(1).and_then(|x| x.split(':').next()).and_then(|x| x.trim().parse().ok()).expect("no window")
    }
    fn nth(look: &str, part: &str) -> i64 {
        look.lines().find(|l| l.contains(part)).unwrap_or_else(|| panic!("no {part} in {look}")).split(' ').next().unwrap().parse().unwrap()
    }

    #[test]
    #[ignore]
    fn programs_work_in_the_background() {
        let was = front();
        let w = opened("TextEdit");
        let seen = act("app.look", json!({ "window": w })).unwrap();
        println!("{seen}");
        let n = nth(&seen, " document");
        assert!(act("app.type", json!({ "window": w, "n": n, "text": "abc" })).unwrap().contains("reads \"abc\""));
        assert!(act("app.type", json!({ "window": w, "n": n, "text": "def", "add": true })).unwrap().contains("abcdef"));
        let new = act("app.look", json!({ "window": w, "find": "new" })).unwrap();
        assert!(act("app.press", json!({ "window": w, "n": nth(&new, "menu item \"New\"") })).unwrap().contains("New window"));
        let paste = act("app.look", json!({ "window": w, "find": "paste" })).unwrap();
        println!("{paste}");
        assert!(act("app.key", json!({ "window": w, "key": "enter" })).is_err());
        for o in ours() {
            println!("{}: hidden {:?}, on screen {}", o.name, hidden(o.pid), on_screen(o.pid));
        }
        assert_eq!(front(), was);
        println!("closed, left open: {:?}", close());
    }

    #[test]
    #[ignore]
    fn a_program_of_the_user_is_refused() {
        let mut mine = Command::new("/usr/bin/open").args(["-g", "-a", "Calculator"]).spawn().unwrap();
        mine.wait().unwrap();
        std::thread::sleep(Duration::from_secs(3));
        let e = act("app.open", json!({ "app": "Calculator" })).unwrap_err();
        assert!(e.contains("has Calculator open"), "{e}");
    }
}
