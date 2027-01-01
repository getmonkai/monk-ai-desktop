// Programs through the system list of windows, buttons and fields (UI Automation). Nothing here is about one certain program.
#[cfg(windows)]
pub use super::space::{close, facts, go};

#[cfg(target_os = "linux")]
pub use super::linux::{close, facts, go};

#[cfg(target_os = "macos")]
pub use super::mac::{close, facts, go};

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
const ONLY: &str = "Monk AI can use other programs on Windows, Mac and Linux only for now.";
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn facts(_action: &str, _args: &mut serde_json::Value) -> Result<Option<(String, String)>, String> {
    Err(ONLY.into())
}
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn go(_action: &str, _args: &serde_json::Value, _stop: &dyn Fn() -> bool) -> Result<super::Did, String> {
    Err(ONLY.into())
}
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn close() -> Vec<String> {
    vec![]
}

// What the systems share, so the model reads the same words from all of them.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub(super) mod common {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, mpsc};
    use std::time::{Duration, Instant};

    use serde_json::Value;

    pub type Res<T> = Result<T, String>;

    pub const SHOWN: usize = 40;
    pub const TEXT_MAX: usize = 3000;
    pub const TYPE_MAX: usize = 5000;
    #[cfg(not(target_os = "macos"))]
    // Key by key is slow, and a text must not stop halfway for lack of time.
    pub const KEYS_MAX: usize = 1000;
    #[cfg(not(target_os = "macos"))]
    pub const LONG_SIDE: i32 = 1280;
    // A Mac has no pictures of windows for jobs.
    const UNREADABLE: &str = if cfg!(target_os = "macos") { "Nothing in this window can be read this way." } else { "Nothing in this window can be read this way. Take a picture of it with app.picture and click with app.click." };
    const UNCHECKED: &str = if cfg!(target_os = "macos") { "Typed, but the field cannot be read back. Look again to check." } else { "Typed, but the field cannot be read back. Take a picture to check." };
    pub const GONE: &str = "That item is not in the window any more. Look again.";

    // One call. It runs on its own thread, so a hung window or a dialog that holds a call cannot hold the job.
    #[derive(Clone, Default)]
    pub struct Call {
        cancel: Arc<AtomicBool>,
        // Something was done to the window, so a late answer is not the same as a failure.
        sent: Arc<AtomicBool>,
    }
    impl Call {
        pub fn check(&self) -> Res<()> {
            if self.cancel.load(Ordering::SeqCst) { Err("Stopped.".into()) } else { Ok(()) }
        }
        pub fn sleep(&self, ms: u64) -> Res<()> {
            std::thread::sleep(Duration::from_millis(ms));
            self.check()
        }
        // Asked right before anything is done to a window: a call that was given up on must not act late.
        pub fn act(&self) -> Res<()> {
            self.check()?;
            self.sent.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    pub fn run<T: Send + 'static>(stop: &dyn Fn() -> bool, secs: u64, f: impl FnOnce(&Call) -> Res<T> + Send + 'static) -> Res<T> {
        let call = Call::default();
        let (tx, rx) = mpsc::channel();
        let c = call.clone();
        std::thread::spawn(move || {
            #[cfg(windows)]
            let com = unsafe {
                use windows_sys::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
                use windows_sys::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext};
                SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
                CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32) >= 0
            };
            let _ = tx.send(f(&c));
            #[cfg(windows)]
            if com {
                unsafe { windows_sys::Win32::System::Com::CoUninitialize() };
            }
        });
        let end = Instant::now() + Duration::from_secs(secs);
        loop {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(r) => return r,
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err("Monk AI could not read that window.".into()),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            let stopped = stop();
            if stopped || Instant::now() >= end {
                call.cancel.store(true, Ordering::SeqCst);
                let why = if stopped { "Stopped." } else { "The window is not answering." };
                return Err(if call.sent.load(Ordering::SeqCst) { format!("{why} The step was already sent, so look again before doing it once more.") } else { why.into() });
            }
        }
    }

    pub fn num(args: &Value, k: &str) -> Res<i64> {
        args[k].as_i64().or_else(|| args[k].as_str().and_then(|s| s.trim().parse().ok())).ok_or_else(|| format!("Give the {k} as a number."))
    }

    // One line, short: text from a window must not look like lines of our own.
    pub fn tidy(s: &str, max: usize) -> String {
        let one = s.split(|c: char| c.is_whitespace() || c.is_control()).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ");
        if one.chars().count() <= max { one } else { format!("{}...", one.chars().take(max).collect::<String>()) }
    }

    #[derive(Debug, Clone, PartialEq)]
    pub struct App {
        pub name: String,
        pub exe: String,
        // The program file and what its shortcut adds. Empty for one that Windows only opens on the user's screen.
        pub file: String,
        pub line: String,
    }

    pub fn resolve<'a>(want: &str, apps: &'a [App]) -> Res<&'a App> {
        let want = want.trim().to_lowercase();
        if want.is_empty() {
            return Err("Say which program to open.".into());
        }
        let words: Vec<&str> = want.split_whitespace().collect();
        let low = |a: &App| a.name.to_lowercase();
        if let Some(a) = apps.iter().find(|a| low(a) == want) {
            return Ok(a);
        }
        let tests: [&dyn Fn(&str) -> bool; 3] = [&|n| n.starts_with(&want), &|n| n.contains(&want), &|n| words.iter().all(|w| n.contains(w))];
        let mut near: Vec<&App> = Vec::new();
        for t in tests {
            near = apps.iter().filter(|a| t(&low(a))).collect();
            if near.len() == 1 {
                return Ok(near[0]);
            }
            if !near.is_empty() {
                break;
            }
        }
        if near.is_empty() {
            near = apps.iter().filter(|a| words.iter().any(|w| w.len() > 2 && low(a).contains(w))).collect();
        }
        let names: Vec<&str> = near.iter().take(5).map(|a| a.name.as_str()).collect();
        Err(match names.len() {
            0 => "No installed program has that name.".into(),
            _ => format!("Say which one exactly: {}.", names.join(", ")),
        })
    }

    // "field 'Characters to copy :'" is about Characters to copy.
    pub fn find_words(s: &str) -> Vec<String> {
        s.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty() && !["field", "button", "the", "a"].contains(w)).map(String::from).collect()
    }

    // The positions in now that were not there before, counting doubles.
    pub fn fresh(old: &[String], now: &[String]) -> Vec<usize> {
        let mut have: HashMap<&str, usize> = HashMap::new();
        for l in old {
            *have.entry(l).or_default() += 1;
        }
        (0..now.len())
            .filter(|&i| match have.get_mut(now[i].as_str()) {
                Some(n) if *n > 0 => {
                    *n -= 1;
                    false
                }
                _ => true,
            })
            .collect()
    }

    pub fn plain(s: &str) -> String {
        s.replace("\r\n", "\n").replace('\r', "\n").trim_end_matches('\n').to_string()
    }

    // No copy and paste: the clipboard is the user's.
    #[cfg(not(target_os = "macos"))]
    pub const KEY_NAMES: [&str; 13] = ["enter", "escape", "tab", "backspace", "left", "right", "up", "down", "page up", "page down", "home", "end", "delete"];
    #[cfg(not(target_os = "macos"))]
    pub const WITH_CTRL: [&str; 6] = ["ctrl+s", "ctrl+z", "ctrl+a", "ctrl+f", "ctrl+n", "ctrl+o"];

    // The one name of an allowed key, however it was written.
    #[cfg(not(target_os = "macos"))]
    pub fn key_name(s: &str) -> Res<&'static str> {
        let s: String = s.to_lowercase().chars().filter(|c| !c.is_whitespace() && *c != '_' && *c != '-').collect();
        let s = s.trim_start_matches("arrow").trim_end_matches("arrow");
        let s = match s {
            "esc" => "escape",
            "return" => "enter",
            "del" => "delete",
            other => other,
        };
        let found = WITH_CTRL.iter().copied().find(|k| *k == s).or_else(|| KEY_NAMES.iter().copied().find(|k| k.replace(' ', "") == s));
        found.ok_or_else(|| format!("That key is not allowed. Use one of: {}, {}.", KEY_NAMES.join(", "), WITH_CTRL.join(", ")))
    }

    // One thing in a window, as look() lists it.
    pub trait Entry {
        fn usable(&self) -> bool;
        fn line(&self) -> &str;
    }

    pub fn listing<P: Entry>(parts: &[P], find: &str, mut shown_line: impl FnMut(&P) -> String) -> String {
        let words = find_words(find);
        let has = |p: &P, x: &String| p.line().to_lowercase().contains(x.as_str());
        let every = |p: &P| words.iter().all(|x| has(p, x));
        // Nothing with all the words: then the whole list, or the model would lose the numbers it needs.
        let missed = !words.is_empty() && !parts.iter().any(every);
        let (mut out, mut numbered, mut text, mut left) = (Vec::new(), 0, 0, 0);
        for p in parts.iter().filter(|p| missed || every(p)) {
            let room = if p.usable() { numbered < SHOWN } else { text + p.line().len() <= TEXT_MAX };
            if !room {
                left += 1;
                continue;
            }
            if p.usable() {
                numbered += 1;
            } else {
                text += p.line().len();
            }
            out.push(shown_line(p));
        }
        if left > 0 {
            out.push(format!("{left} more not shown. Use find with a word to see them."));
        }
        if out.is_empty() {
            out.push(UNREADABLE.to_string());
        } else if missed {
            out.insert(0, "Nothing matches those words. This is all there is:".into());
        }
        out.join("\n")
    }

    // What a press, key or click changed. now(i): the line for the i-th of the new lines.
    pub fn difference(new_windows: &[(isize, String)], closed: bool, old: &[String], last: &[String], mut now: impl FnMut(usize) -> String) -> String {
        let mut out: Vec<String> = new_windows.iter().map(|(h, title)| format!("New window {h}: {}. Use app.look on it.", tidy(title, 120))).collect();
        if closed {
            out.push("The window closed.".into());
        } else {
            let new = fresh(old, last);
            out.extend(new.iter().take(15usize.saturating_sub(out.len())).map(|&i| format!("Now: {}", now(i))));
            if new.is_empty() {
                out.extend(fresh(last, old).iter().map(|&i| format!("Gone: {}", old[i])));
            }
            if new.len() > 15 {
                out.truncate(14);
                out.push("More changed. Use app.look.".into());
            }
        }
        out.truncate(15);
        if out.is_empty() { "Nothing changed.".into() } else { out.join("\n") }
    }

    pub fn typed(read: Option<String>, want: &str) -> String {
        match read {
            Some(now) if plain(&now) == plain(want) => format!("Typed. The field now reads \"{}\".", tidy(&now, 300)),
            Some(now) => format!("The text did not arrive as typed. The field reads \"{}\".", tidy(&now, 300)),
            None => UNCHECKED.into(),
        }
    }

    #[cfg(not(target_os = "macos"))]
    pub fn scale(w: i32, h: i32) -> f64 {
        (LONG_SIDE as f64 / w.max(h) as f64).min(1.0)
    }

    // Shrinks by averaging, and drops the fourth byte.
    #[cfg(not(target_os = "macos"))]
    pub fn shrink(bgra: &[u8], w: usize, h: usize, nw: usize, nh: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(nw * nh * 3);
        for y in 0..nh {
            let (y0, y1) = (y * h / nh, ((y + 1) * h / nh).max(y * h / nh + 1));
            for x in 0..nw {
                let (x0, x1) = (x * w / nw, ((x + 1) * w / nw).max(x * w / nw + 1));
                let mut sum = [0u32; 3];
                for yy in y0..y1 {
                    for px in bgra[(yy * w + x0) * 4..(yy * w + x1) * 4].chunks_exact(4) {
                        sum = [sum[0] + px[2] as u32, sum[1] + px[1] as u32, sum[2] + px[0] as u32];
                    }
                }
                let n = ((y1 - y0) * (x1 - x0)) as u32;
                out.extend(sum.map(|s| (s / n) as u8));
            }
        }
        out
    }

    // Saves a picture of a window where the model's side picks it up.
    #[cfg(not(target_os = "macos"))]
    pub fn save_png(rgb: &[u8], nw: u32, nh: u32) -> Res<std::path::PathBuf> {
        let fail = |_| "Monk AI could not save the picture.".to_string();
        // Pictures of windows do not stay around.
        for old in std::fs::read_dir(std::env::temp_dir()).into_iter().flatten().flatten() {
            if old.file_name().to_string_lossy().starts_with("monk-window-") && old.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|e| e > Duration::from_secs(600))) {
                let _ = std::fs::remove_file(old.path());
            }
        }
        let path = std::env::temp_dir().join(format!("monk-window-{:032x}.png", rand::random::<u128>()));
        let file = std::fs::File::create_new(&path).map_err(fail)?;
        let mut png = png::Encoder::new(std::io::BufWriter::new(file), nw, nh);
        png.set_color(png::ColorType::Rgb);
        png.set_depth(png::BitDepth::Eight);
        let mut out = png.write_header().map_err(|_| "Monk AI could not save the picture.")?;
        out.write_image_data(rgb).and_then(|()| out.finish()).map_err(|_| "Monk AI could not save the picture.")?;
        Ok(path)
    }
}

#[cfg(windows)]
pub(super) mod win {
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};
    use std::ptr::null_mut;
    use std::sync::{LazyLock, Mutex};
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};
    use uiautomation::patterns::{UIExpandCollapsePattern, UIInvokePattern, UILegacyIAccessiblePattern, UISelectionItemPattern, UITextPattern, UITogglePattern, UIValuePattern};
    use uiautomation::types::{ControlType, ExpandCollapseState, Handle, ToggleState, TreeScope, UIProperty};
    use uiautomation::{UIAutomation, UIElement};
    use windows_sys::Win32::Foundation::{CloseHandle, HWND, LPARAM, POINT, RECT};
    use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
    use windows_sys::Win32::Graphics::Gdi::{ScreenToClient, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, SelectObject};
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
    use windows_sys::Win32::Storage::Xps::PrintWindow;
    use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentProcess, GetCurrentThreadId, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    use super::common::*;
    use super::super::{Did, gate};

    pub fn facts(action: &str, args: &mut Value) -> Res<Option<(String, String)>> {
        let (action, mut a) = (action.to_string(), args.clone());
        let (a, app) = run(&|| false, 40, move |c| {
            let app = facts_here(c, &action, &mut a)?;
            Ok((a, app))
        })?;
        *args = a;
        Ok(Some(app))
    }

    pub fn go(action: &str, args: &Value, stop: &dyn Fn() -> bool) -> Res<Did> {
        let (action, a) = (action.to_string(), args.clone());
        run(stop, 40, move |c| match action.as_str() {
            "apps.list" => list(),
            "app.open" => open(c, &a),
            "app.look" => look(c, &a),
            "app.press" => press(c, &a),
            "app.type" => type_text(c, &a),
            "app.key" => key(c, &a),
            "app.picture" => picture(c, &a),
            "app.click" => click(c, &a),
            _ => Err("Jobs cannot do that.".into()),
        })
    }

    fn facts_here(c: &Call, action: &str, args: &mut Value) -> Res<(String, String)> {
        if action == "app.open" {
            let apps = installed(c)?;
            let app = resolve(args["app"].as_str().unwrap_or(""), &apps)?;
            args["name"] = json!(app.name);
            args["file"] = json!(app.file);
            args["line"] = json!(app.line);
            return Ok((app.exe.clone(), app.name.clone()));
        }
        let w = window(c, num(args, "window")?)?;
        let closed = gate::closed_app(&w.exe, &w.title, &[]).is_some();
        args["dialog"] = json!(text_of(w.h, true) == "#32770");
        match action {
            // A closed window is not read at all; the gate says why.
            "app.press" | "app.type" if !closed => {
                let live = find(c, &w, num(args, "n")?)?;
                args["name"] = json!(live.name);
                args["kind"] = json!(live.kind);
            }
            // What is really there, next to what the model says it clicks.
            "app.click" if !closed => {
                let seen = lock(&PICTURES).get(&w.h).copied();
                let (r, x, y) = (rect(w.h)?, num(args, "x")?, num(args, "y")?);
                let el = seen.and_then(|(_, _, s)| auto().ok()?.element_from_point(uiautomation::types::Point::new(r.left + ((x as f64 + 0.5) / s) as i32, r.top + ((y as f64 + 0.5) / s) as i32)).ok());
                args["name"] = json!(el.and_then(|e| e.get_name().ok()).unwrap_or_default());
            }
            "app.key" => args["name"] = json!(parse_key(args["key"].as_str().unwrap_or(""))?.name),
            _ => {}
        }
        Ok((w.exe, w.title))
    }

    // ---- Windows

    fn hw(h: isize) -> HWND {
        h as *mut c_void
    }
    unsafe extern "system" fn collect(h: HWND, out: LPARAM) -> i32 {
        unsafe { (*(out as *mut Vec<isize>)).push(h as isize) };
        1
    }
    fn top_windows() -> Vec<isize> {
        let mut v: Vec<isize> = Vec::new();
        unsafe { EnumWindows(Some(collect), &mut v as *mut _ as LPARAM) };
        v
    }
    fn text_of(h: isize, class: bool) -> String {
        let mut b = [0u16; 512];
        let n = unsafe { if class { GetClassNameW(hw(h), b.as_mut_ptr(), 512) } else { GetWindowTextW(hw(h), b.as_mut_ptr(), 512) } };
        String::from_utf16_lossy(&b[..n.max(0) as usize])
    }
    fn pid_of(h: isize) -> u32 {
        let mut p = 0;
        unsafe { GetWindowThreadProcessId(hw(h), &mut p) };
        p
    }
    fn root(h: isize, how: u32) -> isize {
        unsafe { GetAncestor(hw(h), how) as isize }
    }
    // Visible, and not one Windows keeps hidden (sleeping Store apps, other desktops).
    fn shown(h: isize) -> bool {
        let mut cloaked = 0u32;
        unsafe {
            DwmGetWindowAttribute(hw(h), DWMWA_CLOAKED as u32, &mut cloaked as *mut _ as *mut c_void, 4);
            IsWindowVisible(hw(h)) != 0 && cloaked == 0
        }
    }
    fn listed(h: isize) -> bool {
        shown(h) && !text_of(h, false).trim().is_empty() && unsafe { GetWindowLongPtrW(hw(h), GWL_EXSTYLE) } as u32 & WS_EX_TOOLWINDOW == 0 && text_of(h, true) != "Progman"
    }

    fn exe_of_pid(pid: u32) -> Option<String> {
        unsafe {
            let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if p.is_null() {
                return None;
            }
            let (mut b, mut n) = ([0u16; 1024], 1024u32);
            let ok = QueryFullProcessImageNameW(p, 0, b.as_mut_ptr(), &mut n);
            CloseHandle(p);
            (ok != 0).then(|| String::from_utf16_lossy(&b[..n as usize]).rsplit('\\').next().unwrap_or("").to_string())
        }
    }

    // A process that cannot even be asked counts as one running as administrator.
    fn elevated(process: *mut c_void) -> bool {
        unsafe {
            let mut token = null_mut();
            if OpenProcessToken(process, TOKEN_QUERY, &mut token) == 0 {
                return true;
            }
            let mut e: TOKEN_ELEVATION = zeroed();
            let mut n = 0;
            let ok = GetTokenInformation(token, TokenElevation, &mut e as *mut _ as *mut c_void, size_of::<TOKEN_ELEVATION>() as u32, &mut n);
            CloseHandle(token);
            ok == 0 || e.TokenIsElevated != 0
        }
    }
    fn above_us(pid: u32) -> bool {
        unsafe {
            if elevated(GetCurrentProcess()) {
                return false;
            }
            let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if p.is_null() {
                return true;
            }
            let high = elevated(p);
            CloseHandle(p);
            high
        }
    }

    // The program a window belongs to, and its process. None: a Store app whose own window is not there right now.
    pub fn program(h: isize) -> Option<(String, u32)> {
        let pid = pid_of(h);
        // A console window shows whatever runs in it, which makes it a terminal whatever the program is called.
        if ["ConsoleWindowClass", "CASCADIA_HOSTING_WINDOW_CLASS"].contains(&text_of(h, true).as_str()) {
            return Some(("conhost.exe".into(), pid));
        }
        let exe = exe_of_pid(pid).unwrap_or_default();
        if !exe.eq_ignore_ascii_case("ApplicationFrameHost.exe") {
            return Some((exe, pid));
        }
        // Store apps share one frame program. The app itself owns the window inside.
        let mut kids: Vec<isize> = Vec::new();
        unsafe { EnumChildWindows(hw(h), Some(collect), &mut kids as *mut _ as LPARAM) };
        let child = kids.into_iter().find(|&k| pid_of(k) != pid && text_of(k, true) == "Windows.UI.Core.CoreWindow")?;
        Some((exe_of_pid(pid_of(child))?, pid_of(child)))
    }

    #[derive(Clone)]
    pub(super) struct Win {
        pub h: isize,
        // The window's own process, and the program's: they differ for Store apps.
        pub pid: u32,
        pub app_pid: u32,
        pub exe: String,
        pub title: String,
    }

    pub(super) fn window(c: &Call, id: i64) -> Res<Win> {
        let h = id as isize;
        // Only a whole window: a part of one would slip past the title checks.
        if unsafe { IsWindow(hw(h)) == 0 || IsWindowVisible(hw(h)) == 0 } || root(h, GA_ROOT) != h {
            return Err("That window is not open. Use apps.list.".into());
        }
        if unsafe { IsHungAppWindow(hw(h)) } != 0 {
            return Err("That program is not responding.".into());
        }
        let found = program(h).or_else(|| {
            if unsafe { IsIconic(hw(h)) } != 0 {
                unsafe { ShowWindow(hw(h), SW_SHOWNOACTIVATE) };
                c.sleep(700).ok()?;
            }
            program(h)
        });
        let Some((exe, app_pid)) = found else { return Err("That window is not ready. Bring it up and look again.".into()) };
        let pid = pid_of(h);
        if above_us(pid) || above_us(app_pid) {
            return Err("That window runs as administrator, so Monk AI can't use it.".into());
        }
        let mut title = text_of(h, false);
        // A small dialog of a closed window is closed too.
        let owner = root(h, GA_ROOTOWNER);
        if owner != h {
            title = format!("{title} ({})", text_of(owner, false));
        }
        Ok(Win { h, pid, app_pid, exe, title })
    }

    fn list() -> Res<Did> {
        let mut out = Vec::new();
        for h in top_windows().into_iter().filter(|&h| listed(h)) {
            let title = text_of(h, false);
            let exe = program(h).map_or_else(|| "app".into(), |p| p.0);
            if gate::closed_app(&exe, &title, &[]).is_none() {
                out.push(format!("{h}, {exe}, {}", tidy(&title, 120)));
            }
        }
        Ok(Did { text: if out.is_empty() { "Jobs have no programs open yet. Open one with app.open.".into() } else { out.join("\n") }, outside: !out.is_empty(), ..Default::default() })
    }

    // What the user can see right now. Called on the user's side.
    pub fn on_screen() -> Vec<isize> {
        top_windows().into_iter().filter(|&h| shown(h)).collect()
    }

    // Asks each window to close, and names those that stay.
    pub fn close_all() -> Res<Vec<String>> {
        let open = || top_windows().into_iter().filter(|&h| listed(h)).collect::<Vec<_>>();
        for h in open() {
            unsafe { PostMessageW(hw(h), WM_CLOSE, 0, 0) };
        }
        let end = Instant::now() + Duration::from_secs(4);
        while !open().is_empty() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(100));
        }
        Ok(open().into_iter().map(|h| tidy(&text_of(h, false), 80)).collect())
    }

    // ---- Opening programs

    // A fixed script: nothing the model wrote goes near a shell.
    const FIND_APPS: &str = "[Console]::OutputEncoding=[Text.Encoding]::UTF8;$s=New-Object -ComObject WScript.Shell;$a=@(Get-StartApps|%{@{n=$_.Name;id=$_.AppID}});$l=@(foreach($d in [Environment]::GetFolderPath('CommonStartMenu'),[Environment]::GetFolderPath('StartMenu')){Get-ChildItem -LiteralPath $d -Recurse -Filter *.lnk -ErrorAction SilentlyContinue|%{@{n=$_.BaseName;p=$_.FullName;t=($k=$s.CreateShortcut($_.FullName)).TargetPath;g=$k.Arguments}}});$p=@(Get-AppxPackage|%{$k=$_;try{[xml]$m=Get-Content -LiteralPath \"$($k.InstallLocation)\\AppxManifest.xml\" -Raw -ErrorAction Stop;foreach($x in $m.Package.Applications.Application){if($x.EntryPoint -eq 'Windows.FullTrustApplication' -or $x.RuntimeBehavior -in 'win32App','packagedClassicApp'){@{i=\"$($k.PackageFamilyName)!$($x.Id)\";e=\"$($k.InstallLocation)\\$($x.Executable)\"}}}}catch{}});ConvertTo-Json -Compress -Depth 3 @{a=$a;l=$l;p=$p}";

    fn installed(c: &Call) -> Res<Vec<App>> {
        use std::os::windows::process::CommandExt;
        let fail = || "Monk AI could not read the list of installed programs.".to_string();
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
        let mut child = std::process::Command::new(format!("{root}\\System32\\WindowsPowerShell\\v1.0\\powershell.exe"))
            .args(["-NoProfile", "-NonInteractive", "-Command", FIND_APPS])
            .creation_flags(0x0800_0000) // no window
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|_| fail())?;
        let mut pipe = child.stdout.take().ok_or_else(fail)?;
        let reader = std::thread::spawn(move || {
            let mut s = String::new();
            std::io::Read::read_to_string(&mut pipe, &mut s).map(|_| s)
        });
        let end = Instant::now() + Duration::from_secs(30);
        while !reader.is_finished() {
            if c.sleep(50).is_err() || Instant::now() > end {
                let _ = child.kill();
                return Err(fail());
            }
        }
        let _ = child.wait();
        let out = reader.join().ok().and_then(Result::ok).ok_or_else(fail)?;
        Ok(apps_from(&serde_json::from_str(out.trim_start_matches('\u{feff}').trim()).map_err(|_| fail())?))
    }

    fn apps_from(v: &Value) -> Vec<App> {
        let s = |x: &Value, k: &str| x[k].as_str().unwrap_or("").to_string();
        let list = |k: &str| v[k].as_array().cloned().unwrap_or_default();
        let (links, packed) = (list("l"), list("p"));
        let mut apps: Vec<App> = Vec::new();
        for a in list("a") {
            let (name, id) = (s(&a, "n"), s(&a, "id"));
            // A web link in the Start menu is not a program.
            if name.is_empty() || id.is_empty() || id.to_lowercase().starts_with("http") {
                continue;
            }
            let link = links.iter().find(|l| s(l, "n").eq_ignore_ascii_case(&name));
            // A packaged program that is a classic one inside says so in its manifest; the others need the user's desktop.
            let (file, line) = match (packed.iter().find(|p| s(p, "i").eq_ignore_ascii_case(&id)), link) {
                (Some(p), _) => (s(p, "e"), String::new()),
                (_, Some(l)) => (s(l, "t"), s(l, "g")),
                _ => (at_folder(&id), String::new()),
            };
            apps.push(App { exe: exe_name(&name, &id, &file), name, file: only_exe(file), line });
        }
        for l in &links {
            let (name, to) = (s(l, "n"), s(l, "t"));
            if to.to_lowercase().ends_with(".exe") && !apps.iter().any(|a| a.name.eq_ignore_ascii_case(&name)) {
                apps.push(App { exe: exe_name(&name, "", &to), name, file: to, line: s(l, "g") });
            }
        }
        apps
    }

    fn only_exe(file: String) -> String {
        if file.to_lowercase().ends_with(".exe") { file } else { String::new() }
    }
    // Windows names some programs by a known folder.
    fn at_folder(id: &str) -> String {
        let known = [("{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}", "SystemRoot", "\\System32"), ("{F38BF404-1D43-42F2-9305-67DE0B28FC23}", "SystemRoot", ""), ("{6D809377-6AF0-444B-8957-A3773F02200E}", "ProgramW6432", ""), ("{7C5A40EF-A0FB-4BFC-874A-C0F2E0B9FA8E}", "ProgramFiles(x86)", "")];
        for (guid, var, more) in known {
            if let Some(rest) = id.get(..guid.len()).filter(|g| g.eq_ignore_ascii_case(guid)).map(|_| &id[guid.len()..]) {
                return std::env::var(var).map(|v| format!("{v}{more}{rest}")).unwrap_or_default();
            }
        }
        if id.get(1..3) == Some(":\\") { id.into() } else { String::new() }
    }

    // The program's file name, so the gate knows a terminal or a security window under any other name.
    fn exe_name(name: &str, id: &str, to: &str) -> String {
        let (id, to) = (id.to_lowercase(), to.to_lowercase());
        let file = |s: &str| s.rsplit('\\').next().unwrap_or("").to_string();
        for (part, closed) in [("windowsterminal", "windowsterminal.exe"), ("powershell", "powershell.exe"), ("sechealthui", "securityhealthsystray.exe"), ("\\cmd.exe", "cmd.exe"), ("git-bash", "bash.exe")] {
            if id.contains(part) || to.contains(part) {
                return closed.into();
            }
        }
        match to.rsplit('.').next() {
            Some("exe") => file(&to),
            Some("bat" | "cmd") => "cmd.exe".into(),
            Some("ps1") => "powershell.exe".into(),
            Some("msc") => "mmc.exe".into(),
            _ if id.ends_with(".exe") => file(&id),
            _ if id.ends_with(".msc") => "mmc.exe".into(),
            _ => name.to_lowercase(),
        }
    }

    fn open(c: &Call, args: &Value) -> Res<Did> {
        let t = |k: &str| args[k].as_str().unwrap_or("");
        let (name, file, line) = (t("name"), t("file"), t("line"));
        if name.is_empty() || !file.to_lowercase().ends_with(".exe") {
            return Err("That program was not found.".into());
        }
        let before: Vec<isize> = top_windows().into_iter().filter(|&h| listed(h)).collect();
        let want = name.to_lowercase();
        let stem = |s: &str| s.to_lowercase().trim_end_matches(".exe").to_string();
        let exe = exe_name(name, "", file);
        let like = |h: isize| {
            let t = text_of(h, false).to_lowercase();
            let p = program(h).map(|p| stem(&p.0)).unwrap_or_default();
            t.contains(&want) || (!p.is_empty() && (p == stem(&exe) || want.replace(' ', "").contains(&p)))
        };
        let open = before.iter().copied().find(|&h| like(h));
        if open.is_none() {
            use std::os::windows::process::CommandExt;
            c.act()?;
            let none = std::process::Stdio::null;
            // It starts on the desktop this runs on. One that wants an administrator does not start, so no such question shows up.
            let mut p = std::process::Command::new(file);
            p.raw_arg(line).stdin(none()).stdout(none()).stderr(none());
            if let Some(d) = std::path::Path::new(file).parent().filter(|_| !file.contains("\\WindowsApps\\")) {
                p.current_dir(d);
            }
            p.spawn().map_err(|e| if e.raw_os_error() == Some(740) { format!("{name} needs an administrator, so jobs do not use it.") } else { format!("{name} could not be started.") })?;
        }
        let start = Instant::now();
        let mut found = open;
        let mut new: Vec<isize> = Vec::new();
        while found.is_none() && start.elapsed() < Duration::from_secs(8) {
            c.sleep(200)?;
            new = top_windows().into_iter().filter(|&h| listed(h) && !before.contains(&h)).collect();
            found = new.iter().copied().find(|&h| like(h));
        }
        // Or a window under a name of its own.
        let found = found.or_else(|| new.first().copied());
        let Some(h) = found else { return Ok(Did { text: format!("{name} was started, but no window showed up yet. Use apps.list."), ..Default::default() }) };
        let (title, exe) = (text_of(h, false), program(h).map_or_else(|| exe.clone(), |p| p.0));
        if gate::closed_app(&exe, &title, &[]).is_some() {
            return Ok(Did { text: format!("{name} was opened, but its window is closed to jobs."), ..Default::default() });
        }
        let how = if open.is_some() { "It was already open." } else { "Opened." };
        Ok(Did { text: format!("{how} Window {h}: {}", tidy(&title, 120)), outside: true, ..Default::default() })
    }

    // ---- What a window offers

    // What is remembered between calls: plain facts only, never live objects. Each numbered element as it was last shown.
    struct Item {
        rid: Vec<i32>,
        name: String,
        kind: String,
    }
    static ITEMS: LazyLock<Mutex<HashMap<(isize, u32), Vec<Item>>>> = LazyLock::new(Default::default);
    // The last picture of a window: its size on screen and how much it was shrunk.
    static PICTURES: LazyLock<Mutex<HashMap<isize, (i32, i32, f64)>>> = LazyLock::new(Default::default);
    fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
        m.lock().unwrap_or_else(|e| e.into_inner())
    }

    // A number stays with its element for as long as the window is open. New elements get new numbers.
    fn number(w: &Win, p: &Part) -> usize {
        let mut all = lock(&ITEMS);
        let items = all.entry((w.h, w.pid)).or_default();
        let now = Item { rid: p.rid.clone(), name: p.name.clone(), kind: p.kind.clone() };
        match items.iter().position(|x| x.rid == p.rid) {
            Some(i) => {
                items[i] = now;
                i + 1
            }
            None => {
                items.push(now);
                items.len()
            }
        }
    }

    impl Entry for Part {
        fn usable(&self) -> bool {
            self.usable
        }
        fn line(&self) -> &str {
            &self.line
        }
    }

    pub(super) struct Part {
        pub el: UIElement,
        pub rid: Vec<i32>,
        // The real, whole name: the gate judges this, so it is never filled in or shortened.
        pub name: String,
        pub kind: String,
        pub usable: bool,
        pub line: String,
    }

    fn auto() -> Res<UIAutomation> {
        UIAutomation::new_direct().map_err(|_| "Windows would not let Monk AI read other programs.".into())
    }

    // Menus and drop-down lists are often windows of their own.
    fn popups(w: &Win) -> impl Iterator<Item = isize> + '_ {
        top_windows().into_iter().filter(|&h| h != w.h && shown(h) && [w.pid, w.app_pid].contains(&pid_of(h)) && (text_of(h, true) == "#32768" || (root(h, GA_ROOTOWNER) == w.h && text_of(h, false).is_empty())))
    }

    fn password(el: &UIElement) -> bool {
        // If it cannot be told, it counts as one.
        el.is_password().unwrap_or(true)
    }
    fn value_of(el: &UIElement) -> Option<String> {
        el.get_pattern::<UIValuePattern>().and_then(|p| p.get_value()).ok()
    }
    fn document_text(el: &UIElement) -> Option<String> {
        el.get_pattern::<UITextPattern>().and_then(|p| p.get_document_range()).and_then(|r| r.get_text(TEXT_MAX as i32)).ok()
    }
    fn flag(el: &UIElement, p: UIProperty) -> bool {
        el.get_property_value(p).ok().and_then(|v| v.try_into().ok()).unwrap_or(false)
    }

    fn describe(el: &UIElement) -> Option<Vec<Part>> {
        use ControlType as T;
        let ct = el.get_cached_control_type().ok()?;
        let name = el.get_cached_name().unwrap_or_default();
        let secret = el.is_cached_password().unwrap_or(true);
        let rid = el.get_runtime_id().ok()?;
        let word = match ct {
            T::Button | T::SplitButton => "button",
            T::CheckBox => "checkbox",
            T::ComboBox => "drop-down",
            T::Edit | T::Spinner => "field",
            T::Hyperlink => "link",
            T::ListItem | T::DataItem => "list item",
            T::MenuItem => "menu item",
            T::RadioButton => "radio button",
            T::TabItem => "tab",
            T::TreeItem => "tree item",
            T::Slider => "slider",
            T::Document => "document",
            T::Text => "",
            _ if !name.trim().is_empty() && flag(el, UIProperty::IsInvokePatternAvailable) => "button",
            _ => return None,
        };
        let part = |usable: bool, kind: String, line: String| Part { el: el.clone(), rid: rid.clone(), name: name.clone(), kind, usable, line };
        if ct == T::Text {
            return (!name.trim().is_empty()).then(|| vec![part(false, "text".into(), format!("\"{}\"", tidy(&name, 300)))]);
        }
        let label = if name.trim().is_empty() { String::new() } else { format!(" \"{}\"", tidy(&name, 80)) };
        if secret {
            return Some(vec![part(true, "password".into(), format!("password field{label} (closed)"))]);
        }
        let mut line = format!("{word}{label}");
        if matches!(ct, T::CheckBox | T::Button | T::SplitButton | T::MenuItem) {
            if let Ok(s) = el.get_pattern::<UITogglePattern>().and_then(|p| p.get_toggle_state()) {
                line += match s {
                    ToggleState::On => " (on)",
                    ToggleState::Off => " (off)",
                    ToggleState::Indeterminate => " (mixed)",
                };
            }
        }
        match ct {
            T::RadioButton | T::ListItem | T::TabItem | T::TreeItem | T::DataItem => {
                if el.get_pattern::<UISelectionItemPattern>().and_then(|p| p.is_selected()).unwrap_or(false) {
                    line += " (selected)";
                }
            }
            T::Edit | T::ComboBox | T::Spinner => {
                if let Some(v) = value_of(el) {
                    line += &format!(" = \"{}\"", tidy(&v, 200));
                }
            }
            _ => {}
        }
        if ct != T::Document {
            return Some(vec![part(true, format!("{ct:?}").to_lowercase(), line)]);
        }
        let text = document_text(el).or_else(|| value_of(el)).unwrap_or_default();
        let editable = el.get_pattern::<UIValuePattern>().and_then(|p| p.is_readonly()).map(|r| !r).unwrap_or(false);
        let mut out = vec![part(editable, "document".into(), line)];
        out.extend(text.split(['\r', '\n']).filter(|l| !l.trim().is_empty()).map(|l| part(false, "text".into(), format!("\"{}\"", tidy(l, 300)))));
        Some(out)
    }

    // Everything the user can see in the window, in reading order.
    pub(super) fn snapshot(c: &Call, w: &Win, only: Option<&[i32]>) -> Res<Vec<Part>> {
        let fail = |_| "Monk AI could not read that window.".to_string();
        let a = auto()?;
        let cache = a.create_cache_request().map_err(fail)?;
        for p in [UIProperty::ControlType, UIProperty::Name, UIProperty::IsEnabled, UIProperty::IsOffscreen, UIProperty::IsPassword] {
            cache.add_property(p).map_err(fail)?;
        }
        let every = a.get_control_view_condition().map_err(fail)?;
        let mut out = Vec::new();
        for h in std::iter::once(w.h).chain(popups(w)) {
            c.check()?;
            let found = a.element_from_handle(Handle::from(h)).and_then(|e| e.find_all_build_cache(TreeScope::Descendants, &every, &cache));
            let found = match found {
                Ok(f) => f,
                // A menu can close while it is read.
                Err(_) if h != w.h => continue,
                Err(e) => return Err(fail(e)),
            };
            for el in found {
                c.check()?;
                if el.is_cached_offscreen().unwrap_or(false) || !el.is_cached_enabled().unwrap_or(true) {
                    continue;
                }
                if only.is_none_or(|rid| el.get_runtime_id().is_ok_and(|r| r == rid)) {
                    out.extend(describe(&el).unwrap_or_default());
                }
            }
        }
        Ok(out)
    }

    pub(super) fn find(c: &Call, w: &Win, n: i64) -> Res<Part> {
        let item = usize::try_from(n - 1).ok().and_then(|i| lock(&ITEMS).get(&(w.h, w.pid))?.get(i).map(|x| (x.rid.clone(), x.name.clone(), x.kind.clone())));
        let Some((rid, name, kind)) = item else { return Err("There is no such number. Use app.look on this window first.".into()) };
        let p = snapshot(c, w, Some(&rid))?.into_iter().find(|p| p.usable).ok_or(GONE)?;
        // Lists reuse their rows: the number means what was shown under it, nothing else.
        if p.name != name || p.kind != kind {
            return Err("The window changed since it was looked at. Look again.".into());
        }
        Ok(p)
    }

    fn shown_line(w: &Win, p: &Part) -> String {
        if p.usable && !p.rid.is_empty() { format!("{} {}", number(w, p), p.line) } else { p.line.clone() }
    }

    fn look(c: &Call, args: &Value) -> Res<Did> {
        let w = open_window(c, args)?;
        if unsafe { IsIconic(hw(w.h)) } != 0 {
            unsafe { ShowWindow(hw(w.h), SW_SHOWNOACTIVATE) };
            c.sleep(500)?;
        }
        let mut parts = snapshot(c, &w, None)?;
        // Some programs only build their list once somebody asks for it.
        if parts.iter().filter(|p| p.usable).count() < 3 {
            c.sleep(1000)?;
            parts = snapshot(c, &w, None)?;
        }
        let out = listing(&parts, args["find"].as_str().unwrap_or(""), |p| shown_line(&w, p));
        Ok(Did { text: format!("Window {}: {}\n{}", w.h, tidy(&w.title, 120), out), outside: true, ..Default::default() })
    }

    // The window of a call that is about to do something: checked once more, right here.
    fn open_window(c: &Call, args: &Value) -> Res<Win> {
        let w = window(c, num(args, "window")?)?;
        match gate::closed_app(&w.exe, &w.title, &[]) {
            Some(why) => Err(why.into()),
            None => Ok(w),
        }
    }

    // The element asked about, if it is still what the user was shown.
    fn same(c: &Call, w: &Win, args: &Value) -> Res<Part> {
        let p = find(c, w, num(args, "n")?)?;
        if args["name"].as_str() != Some(p.name.as_str()) || args["kind"].as_str() != Some(p.kind.as_str()) {
            return Err("The window changed since it was looked at. Look again.".into());
        }
        if p.kind == "password" || password(&p.el) {
            return Err("Password boxes are closed to jobs.".into());
        }
        Ok(p)
    }

    // ---- What changed

    struct Before {
        lines: Vec<String>,
        windows: Vec<isize>,
    }
    fn before(c: &Call, w: &Win) -> Res<Before> {
        Ok(Before { lines: snapshot(c, w, None)?.into_iter().map(|p| p.line).collect(), windows: top_windows().into_iter().filter(|&h| listed(h)).collect() })
    }

    // Waits until the window holds still (3 s at most) and says what is different.
    fn changes(c: &Call, w: &Win, old: &Before) -> Res<String> {
        let end = Instant::now() + Duration::from_secs(3);
        let mut parts: Vec<Part> = Vec::new();
        let mut last: Vec<String> = Vec::new();
        for round in 0.. {
            c.sleep(300)?;
            if unsafe { IsWindow(hw(w.h)) == 0 || IsWindowVisible(hw(w.h)) == 0 } {
                break;
            }
            parts = snapshot(c, w, None).unwrap_or_default();
            let lines: Vec<String> = parts.iter().map(|p| p.line.clone()).collect();
            let still = round > 0 && lines == last;
            last = lines;
            if still || Instant::now() > end {
                break;
            }
        }
        let mut new_windows = Vec::new();
        for h in top_windows().into_iter().filter(|&h| listed(h) && pid_of(h) == w.pid && !old.windows.contains(&h)) {
            let title = text_of(h, false);
            if gate::closed_app(&w.exe, &title, &[]).is_none() {
                new_windows.push((h, title));
            }
        }
        let closed = unsafe { IsWindow(hw(w.h)) == 0 || IsWindowVisible(hw(w.h)) == 0 };
        Ok(difference(&new_windows, closed, &old.lines, &last, |i| shown_line(w, &parts[i])))
    }

    fn done(text: String) -> Res<Did> {
        Ok(Did { text, outside: true, ..Default::default() })
    }

    fn press(c: &Call, args: &Value) -> Res<Did> {
        let w = open_window(c, args)?;
        let old = before(c, &w)?;
        let p = same(c, &w, args)?;
        c.act()?;
        let sure = invoke(&p)?;
        let what = changes(c, &w, &old)?;
        done(if sure { what } else { format!("The program did not confirm the press.\n{what}") })
    }

    // By pattern: works behind other windows and leaves the mouse alone. Only one action is ever tried, because one that
    // reports an error may still have happened. False: it reported one.
    fn invoke(p: &Part) -> Res<bool> {
        let el = &p.el;
        let toggle = || el.get_pattern::<UITogglePattern>().ok().map(|x| x.toggle());
        let select = || el.get_pattern::<UISelectionItemPattern>().ok().map(|x| x.select());
        let push = || el.get_pattern::<UIInvokePattern>().ok().map(|x| x.invoke());
        let unfold = || {
            let x = el.get_pattern::<UIExpandCollapsePattern>().ok()?;
            Some(if x.get_state().ok()? == ExpandCollapseState::Expanded { x.collapse() } else { x.expand() })
        };
        let old = || el.get_pattern::<UILegacyIAccessiblePattern>().ok().map(|x| x.do_default_action());
        let first = match p.kind.as_str() {
            "checkbox" => toggle(),
            "radiobutton" | "listitem" | "tabitem" | "treeitem" | "dataitem" => select(),
            _ => push(),
        };
        let did = first.or_else(push).or_else(toggle).or_else(unfold).or_else(select).or_else(old);
        did.map(|r| r.is_ok()).ok_or_else(|| "That item cannot be pressed this way. Use app.picture and app.click.".into())
    }

    // ---- Typing and keys

    // Messages to the field itself. Real key presses and the real mouse belong to the user and are never used (owner, 2027-01-01):
    // from here they would land in whatever the user is doing.
    fn post(h: isize, msg: u32, w: usize, l: isize) -> Res<()> {
        if unsafe { PostMessageW(hw(h), msg, w, l) } != 0 { Ok(()) } else { Err("The program did not take that.".into()) }
    }
    // Waits until the program has worked through what it was sent.
    fn drained(h: isize) -> Res<()> {
        let mut r = 0;
        if unsafe { SendMessageTimeoutW(hw(h), WM_NULL, 0, 0, SMTO_ABORTIFHUNG, 3000, &mut r) } != 0 { Ok(()) } else { Err("The program is not answering.".into()) }
    }
    fn tap(h: isize, vk: u16, ctrl: bool, extended: bool) -> Res<()> {
        let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } as isize;
        let l = 1 | scan << 16 | if extended { 1 << 24 } else { 0 };
        let keys = || {
            post(h, WM_KEYDOWN, vk as usize, l)?;
            post(h, WM_KEYUP, vk as usize, l | 0xC000_0000)?;
            drained(h)
        };
        if !ctrl {
            return keys();
        }
        // The program asks its own keyboard state whether Ctrl is down; that state is shared for a moment.
        unsafe {
            let (me, them) = (GetCurrentThreadId(), GetWindowThreadProcessId(hw(h), null_mut()));
            if AttachThreadInput(me, them, 1) == 0 {
                return Err("The program did not take that key.".into());
            }
            let mut was = [0u8; 256];
            GetKeyboardState(was.as_mut_ptr());
            let mut now = was;
            now[VK_CONTROL as usize] = 0x80;
            SetKeyboardState(now.as_ptr());
            let r = keys();
            SetKeyboardState(was.as_ptr());
            AttachThreadInput(me, them, 0);
            r
        }
    }
    fn letters(c: &Call, h: isize, text: &str) -> Res<()> {
        for (i, ch) in text.chars().enumerate() {
            c.act()?;
            for u in (if ch == '\n' { '\r' } else { ch }).encode_utf16(&mut [0; 2]) {
                post(h, WM_CHAR, *u as usize, 1)?;
            }
            if i % 50 == 49 {
                drained(h)?;
            }
        }
        drained(h)
    }
    // The part of the window that has its keyboard, which on this desktop is nobody else's.
    fn keyboard(w: &Win) -> isize {
        unsafe {
            let mut g: GUITHREADINFO = zeroed();
            g.cbSize = size_of::<GUITHREADINFO>() as u32;
            let ok = GetGUIThreadInfo(GetWindowThreadProcessId(hw(w.h), null_mut()), &mut g) != 0;
            if ok && !g.hwndFocus.is_null() { g.hwndFocus as isize } else { w.h }
        }
    }
    fn secret(h: isize) -> Res<bool> {
        Ok(auto()?.element_from_handle(Handle::from(h)).is_ok_and(|e| password(&e)))
    }

    // A field counts as one line unless it can be shown to hold more.
    fn native_multiline(el: &UIElement) -> bool {
        let Ok(h) = el.get_native_window_handle() else { return false };
        let h: isize = h.into();
        h != 0 && text_of(h, true).to_lowercase().contains("edit") && unsafe { GetWindowLongPtrW(hw(h), GWL_STYLE) } & ES_MULTILINE as isize != 0
    }

    fn type_text(c: &Call, args: &Value) -> Res<Did> {
        let w = open_window(c, args)?;
        let text = args["text"].as_str().ok_or("Give the text to type.")?.replace("\r\n", "\n").replace('\r', "\n");
        let add = args["add"].as_bool().unwrap_or(args["add"] == "true");
        if text.chars().count() > TYPE_MAX || text.chars().any(|x| x.is_control() && x != '\n' && x != '\t') {
            return Err(format!("Type at most {TYPE_MAX} characters of plain text."));
        }
        let p = same(c, &w, args)?;
        let el = &p.el;
        let pattern = el.get_pattern::<UIValuePattern>().ok();
        if !matches!(p.kind.as_str(), "edit" | "document" | "combobox" | "spinner") && pattern.is_none() {
            return Err("That is not a field.".into());
        }
        if pattern.as_ref().is_some_and(|v| v.is_readonly().unwrap_or(false)) {
            return Err("That field cannot be changed.".into());
        }
        let multiline = native_multiline(el);
        if text.contains('\n') && !multiline && p.kind != "document" {
            return Err("That field holds one line only, so text with a line break was not typed.".into());
        }
        let read = || value_of(el).or_else(|| document_text(el));
        // Many fields end their value with a line break of their own; kept, an added text would land after it.
        let had = plain(&read().unwrap_or_default());
        let want = if add { format!("{had}{text}") } else { text.clone() };
        if pattern.is_none() && text.chars().count() > KEYS_MAX {
            return Err(format!("This field takes at most {KEYS_MAX} characters at a time."));
        }
        c.act()?;
        // The old Windows text box only breaks a line on the pair.
        let set = if multiline { want.replace('\n', "\r\n") } else { want.clone() };
        if !pattern.is_some_and(|v| v.set_value(&set).is_ok()) {
            // By keys. Enter and Tab can send or leave, so only a real many-line box gets Enter and nothing gets Tab.
            if text.contains('\t') || (text.contains('\n') && !multiline) {
                return Err("This field can only be typed into key by key, so text with a line break or a tab was not typed.".into());
            }
            if text.chars().count() > KEYS_MAX {
                return Err(format!("This field takes at most {KEYS_MAX} characters at a time."));
            }
            el.set_focus().map_err(|_| "Nothing was typed: that field would not take the keyboard.")?;
            c.sleep(100)?;
            let own: isize = el.get_native_window_handle().map(Into::into).unwrap_or(0);
            let h = if own != 0 { own } else { keyboard(&w) };
            if secret(h)? {
                return Err("Password boxes are closed to jobs.".into());
            }
            tap(h, if add { VK_END } else { b'A' as u16 }, true, add)?;
            if !add && text.is_empty() {
                tap(h, VK_DELETE, false, true)?;
            }
            letters(c, h, &text)?;
        }
        c.sleep(250)?;
        done(typed(read(), &want))
    }

    pub(super) struct Key {
        pub name: &'static str,
        pub vk: u16,
        pub ctrl: bool,
        pub extended: bool,
    }

    const KEYS: [(&str, u16, bool); 13] = [
        ("enter", VK_RETURN, false), ("escape", VK_ESCAPE, false), ("tab", VK_TAB, false), ("backspace", VK_BACK, false),
        ("left", VK_LEFT, true), ("right", VK_RIGHT, true), ("up", VK_UP, true), ("down", VK_DOWN, true),
        ("page up", VK_PRIOR, true), ("page down", VK_NEXT, true), ("home", VK_HOME, true), ("end", VK_END, true), ("delete", VK_DELETE, true),
    ];
    pub(super) fn parse_key(s: &str) -> Res<Key> {
        let name = key_name(s)?;
        if name.starts_with("ctrl+") {
            return Ok(Key { name, vk: name.as_bytes()[5].to_ascii_uppercase() as u16, ctrl: true, extended: false });
        }
        let found = KEYS.iter().find(|k| k.0 == name);
        found.map(|&(name, vk, extended)| Key { name, vk, ctrl: false, extended }).ok_or_else(|| "That key is not allowed.".into())
    }

    fn key(c: &Call, args: &Value) -> Res<Did> {
        let w = open_window(c, args)?;
        let k = parse_key(args["key"].as_str().unwrap_or(""))?;
        let old = before(c, &w)?;
        let h = keyboard(&w);
        if secret(h)? {
            return Err("Password boxes are closed to jobs.".into());
        }
        c.act()?;
        tap(h, k.vk, k.ctrl, k.extended)?;
        done(changes(c, &w, &old)?)
    }

    // ---- Pictures and clicks

    fn rect(h: isize) -> Res<RECT> {
        let mut r: RECT = unsafe { zeroed() };
        if unsafe { GetWindowRect(hw(h), &mut r) } == 0 || r.right <= r.left || r.bottom <= r.top {
            return Err("That window has no size right now.".into());
        }
        Ok(r)
    }

    // The window alone, as blue-green-red-unused bytes from the top. Also works when other windows cover it.
    fn capture(h: isize, w: i32, height: i32) -> Res<Vec<u8>> {
        let fail = || "Monk AI could not take a picture of that window.".to_string();
        unsafe {
            let mut info: BITMAPINFO = zeroed();
            info.bmiHeader = BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -height, biPlanes: 1, biBitCount: 32, ..zeroed() };
            let dc = CreateCompatibleDC(null_mut());
            let mut bits = null_mut();
            let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if bitmap.is_null() {
                DeleteDC(dc);
                return Err(fail());
            }
            let old = SelectObject(dc, bitmap);
            // 2 = PW_RENDERFULLCONTENT: also what the graphics card draws.
            let ok = PrintWindow(hw(h), dc, 2);
            let px = (ok != 0).then(|| std::slice::from_raw_parts(bits as *const u8, w as usize * height as usize * 4).to_vec());
            SelectObject(dc, old);
            DeleteObject(bitmap);
            DeleteDC(dc);
            px.ok_or_else(fail)
        }
    }

    fn picture(c: &Call, args: &Value) -> Res<Did> {
        let w = open_window(c, args)?;
        if unsafe { IsIconic(hw(w.h)) } != 0 {
            unsafe { ShowWindow(hw(w.h), SW_SHOWNOACTIVATE) };
            c.sleep(500)?;
        }
        let r = rect(w.h)?;
        let (wide_px, high) = (r.right - r.left, r.bottom - r.top);
        let s = scale(wide_px, high);
        let (nw, nh) = (((wide_px as f64 * s).round() as u32).max(1), ((high as f64 * s).round() as u32).max(1));
        let rgb = shrink(&capture(w.h, wide_px, high)?, wide_px as usize, high as usize, nw as usize, nh as usize);
        let path = save_png(&rgb, nw, nh)?;
        lock(&PICTURES).insert(w.h, (wide_px, high, s));
        done(json!({ "file": path, "width": nw, "height": nh, "scale": s }).to_string())
    }

    fn click(c: &Call, args: &Value) -> Res<Did> {
        let w = open_window(c, args)?;
        let (x, y) = (num(args, "x")?, num(args, "y")?);
        let seen = lock(&PICTURES).get(&w.h).copied();
        let Some((pw, ph, s)) = seen else { return Err("Take a picture of the window first.".into()) };
        unsafe { SetWindowPos(hw(w.h), HWND_TOP, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE) };
        c.sleep(100)?;
        let old = before(c, &w)?;
        let r = rect(w.h)?;
        if (r.right - r.left, r.bottom - r.top) != (pw, ph) {
            return Err("The window changed size since the picture. Take a new one.".into());
        }
        let at = (r.left + ((x as f64 + 0.5) / s) as i32, r.top + ((y as f64 + 0.5) / s) as i32);
        if x < 0 || y < 0 || at.0 >= r.right || at.1 >= r.bottom {
            return Err("That point is outside the picture.".into());
        }
        let under = unsafe { WindowFromPoint(POINT { x: at.0, y: at.1 }) } as isize;
        let top = root(under, GA_ROOT);
        if pid_of(top) != w.pid || !(top == w.h || popups(&w).any(|p| p == top)) {
            return Err("Another window is in the way at that point, so nothing was clicked.".into());
        }
        if auto()?.element_from_point(uiautomation::types::Point::new(at.0, at.1)).is_ok_and(|e| password(&e)) {
            return Err("Password boxes are closed to jobs.".into());
        }
        let mut p = POINT { x: at.0, y: at.1 };
        unsafe { ScreenToClient(hw(under), &mut p) };
        let l = ((p.y as u16 as u32) << 16 | p.x as u16 as u32) as isize;
        c.act()?;
        post(under, WM_MOUSEMOVE, 0, l)?;
        post(under, WM_LBUTTONDOWN, 1, l)?;
        post(under, WM_LBUTTONUP, 0, l)?;
        done(changes(c, &w, &old)?)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn app(name: &str) -> App {
            App { name: name.into(), exe: format!("{name}.exe"), file: format!("C:\\{name}.exe"), line: String::new() }
        }

        #[test]
        fn a_spoken_name_finds_one_program_or_asks() {
            let apps = ["Paint", "Paint 3D", "Word", "Visual Studio Code", "Visual Studio 2022"].map(app);
            assert_eq!(resolve("paint", &apps).unwrap().name, "Paint");
            assert_eq!(resolve("studio code", &apps).unwrap().name, "Visual Studio Code");
            assert!(resolve("visual", &apps).unwrap_err().contains("Visual Studio Code, Visual Studio 2022"));
            assert!(resolve("zzz", &apps).is_err());
            assert!(resolve(" ", &apps).is_err());
        }

        #[test]
        fn closed_programs_stay_closed_under_other_names() {
            let v = json!({
                "a": [
                    { "n": "Tools", "id": "Microsoft.WindowsTerminal_8wekyb3d8bbwe!App" },
                    { "n": "Blue Box", "id": "{1AC1}\\WindowsPowerShell\\v1.0\\powershell.exe" },
                    { "n": "Safety", "id": "Microsoft.SecHealthUI_8wekyb3d8bbwe!SecHealthUI" },
                    { "n": "Black Box", "id": "SomeId" },
                    { "n": "Script", "id": "OtherId" },
                    { "n": "Calculator", "id": "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App" },
                    { "n": "Site", "id": "https://example.org" },
                ],
                "l": [
                    { "n": "Black Box", "p": "C:\\m\\Black Box.lnk", "t": "C:\\Windows\\System32\\cmd.exe" },
                    { "n": "Script", "p": "C:\\m\\Script.lnk", "t": "C:\\x\\go.bat" },
                    { "n": "Paint", "p": "C:\\m\\Paint.lnk", "t": "C:\\x\\mspaint.exe" },
                ],
            });
            let apps = apps_from(&v);
            assert_eq!(apps.iter().map(|a| a.exe.as_str()).collect::<Vec<_>>(), ["windowsterminal.exe", "powershell.exe", "securityhealthsystray.exe", "cmd.exe", "cmd.exe", "calculator", "mspaint.exe"]);
            for a in &apps[..5] {
                assert!(gate::closed_app(&a.exe, &a.name, &[]).is_some(), "{}", a.name);
            }
            assert_eq!((apps[5].file.as_str(), apps[6].file.as_str()), ("", "C:\\x\\mspaint.exe"));
        }

        #[test]
        fn only_listed_keys() {
            assert_eq!(parse_key("Ctrl+S").map(|k| (k.name, k.vk, k.ctrl)).ok(), Some(("ctrl+s", b'S' as u16, true)));
            assert_eq!(parse_key("PageDown").map(|k| k.name).ok(), Some("page down"));
            assert_eq!(parse_key("arrow up").map(|k| k.name).ok(), Some("up"));
            for k in ["alt+f4", "win", "ctrl+w", "f5", ""] {
                assert!(parse_key(k).is_err(), "{k}");
            }
        }

        #[test]
        fn small_parts() {
            let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
            assert_eq!(fresh(&s(&["a", "b"]), &s(&["a", "c", "a"])), [1, 2]);
            assert_eq!(tidy("one\r\n2 button \"x\"", 80), "one 2 button \"x\"");
            assert_eq!((scale(2560, 1440), scale(800, 600)), (0.5, 1.0));
            assert_eq!(shrink(&[0, 0, 0, 9, 100, 100, 200, 9], 2, 1, 1, 1), [100, 50, 50]);
            assert_eq!(plain("a\r\nb\r"), "a\nb");
        }

        #[test]
        fn a_given_up_call_says_the_step_may_have_happened() {
            let r: Res<()> = run(&|| false, 1, |c| {
                c.act()?;
                std::thread::sleep(Duration::from_millis(1500));
                Ok(())
            });
            assert!(r.unwrap_err().contains("already sent"));
            let r: Res<()> = run(&|| true, 30, |c| c.sleep(500));
            assert_eq!(r.unwrap_err(), "Stopped.");
        }
    }
}
