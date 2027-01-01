// Programs through the system list of windows, buttons and fields (UI Automation). Nothing here is about one certain program.
#[cfg(windows)]
pub use win::{facts, go};

#[cfg(not(windows))]
const ONLY: &str = "Monk AI can use other programs on Windows only for now.";
#[cfg(not(windows))]
pub fn facts(_action: &str, _args: &mut serde_json::Value) -> Result<Option<(String, String)>, String> {
    Err(ONLY.into())
}
#[cfg(not(windows))]
pub fn go(_action: &str, _args: &serde_json::Value, _stop: &dyn Fn() -> bool) -> Result<super::Did, String> {
    Err(ONLY.into())
}

#[cfg(windows)]
mod win {
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, LazyLock, Mutex, mpsc};
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};
    use uiautomation::patterns::{UIExpandCollapsePattern, UIInvokePattern, UILegacyIAccessiblePattern, UISelectionItemPattern, UITextPattern, UITogglePattern, UIValuePattern};
    use uiautomation::types::{ControlType, ExpandCollapseState, Handle, ToggleState, TreeScope, UIProperty};
    use uiautomation::{UIAutomation, UIElement};
    use windows_sys::Win32::Foundation::{CloseHandle, HWND, LPARAM, POINT, RECT};
    use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
    use windows_sys::Win32::Graphics::Gdi::{BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, SelectObject};
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
    use windows_sys::Win32::Storage::Xps::PrintWindow;
    use windows_sys::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
    use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentProcess, GetCurrentThreadId, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
    use windows_sys::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    use super::super::{Did, gate};

    type Res<T> = Result<T, String>;

    const SHOWN: usize = 40;
    const TEXT_MAX: usize = 3000;
    const TYPE_MAX: usize = 5000;
    // Key by key is slow, and a text must not stop halfway for lack of time.
    const KEYS_MAX: usize = 1000;
    const LONG_SIDE: i32 = 1280;
    const GONE: &str = "That item is not in the window any more. Look again.";

    // One call. It runs on its own thread, so a hung window or a dialog that holds a call cannot hold the job.
    #[derive(Clone, Default)]
    pub(super) struct Call {
        cancel: Arc<AtomicBool>,
        // Something was done to the window, so a late answer is not the same as a failure.
        sent: Arc<AtomicBool>,
    }
    impl Call {
        fn check(&self) -> Res<()> {
            if self.cancel.load(Ordering::SeqCst) { Err("Stopped.".into()) } else { Ok(()) }
        }
        fn sleep(&self, ms: u64) -> Res<()> {
            std::thread::sleep(Duration::from_millis(ms));
            self.check()
        }
        // Asked right before anything is done to a window: a call that was given up on must not act late.
        fn act(&self) -> Res<()> {
            self.check()?;
            self.sent.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    pub(super) fn run<T: Send + 'static>(stop: &dyn Fn() -> bool, secs: u64, f: impl FnOnce(&Call) -> Res<T> + Send + 'static) -> Res<T> {
        let call = Call::default();
        let (tx, rx) = mpsc::channel();
        let c = call.clone();
        std::thread::spawn(move || {
            let com = unsafe {
                SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
                CoInitializeEx(null(), COINIT_MULTITHREADED as u32) >= 0
            };
            let _ = tx.send(f(&c));
            if com {
                unsafe { CoUninitialize() };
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
            args["target"] = json!(app.target);
            return Ok((app.exe.clone(), app.name.clone()));
        }
        let w = window(c, num(args, "window")?)?;
        let closed = gate::closed_app(&w.exe, &w.title, &[]).is_some();
        match action {
            // A closed window is not read at all; the gate says why.
            "app.press" | "app.type" if !closed => {
                let live = find(c, &w, num(args, "n")?)?;
                args["name"] = json!(live.name);
                args["kind"] = json!(live.kind);
            }
            "app.key" => args["name"] = json!(parse_key(args["key"].as_str().unwrap_or(""))?.name),
            _ => {}
        }
        Ok((w.exe, w.title))
    }

    fn num(args: &Value, k: &str) -> Res<i64> {
        args[k].as_i64().or_else(|| args[k].as_str().and_then(|s| s.trim().parse().ok())).ok_or_else(|| format!("Give the {k} as a number."))
    }

    // ---- Windows

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }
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
    fn program(h: isize) -> Option<(String, u32)> {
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

    // One line, short: text from a window must not look like lines of our own.
    fn tidy(s: &str, max: usize) -> String {
        let one = s.split(|c: char| c.is_whitespace() || c.is_control()).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ");
        if one.chars().count() <= max { one } else { format!("{}...", one.chars().take(max).collect::<String>()) }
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
        Ok(Did { text: if out.is_empty() { "No windows are open.".into() } else { out.join("\n") }, ..Default::default() })
    }

    // ---- Opening programs

    #[derive(Debug, Clone, PartialEq)]
    pub(super) struct App {
        pub name: String,
        pub exe: String,
        pub target: String,
    }

    // A fixed script: nothing the model wrote goes near a shell.
    const FIND_APPS: &str = "[Console]::OutputEncoding=[Text.Encoding]::UTF8;$s=New-Object -ComObject WScript.Shell;$a=@(Get-StartApps|%{@{n=$_.Name;id=$_.AppID}});$l=@(foreach($d in [Environment]::GetFolderPath('CommonStartMenu'),[Environment]::GetFolderPath('StartMenu')){Get-ChildItem -LiteralPath $d -Recurse -Filter *.lnk -ErrorAction SilentlyContinue|%{@{n=$_.BaseName;p=$_.FullName;t=$s.CreateShortcut($_.FullName).TargetPath}}});ConvertTo-Json -Compress -Depth 3 @{a=$a;l=$l}";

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
        let links = list("l");
        let mut apps: Vec<App> = Vec::new();
        for a in list("a") {
            let (name, id) = (s(&a, "n"), s(&a, "id"));
            // A web link in the Start menu is not a program.
            if name.is_empty() || id.is_empty() || id.to_lowercase().starts_with("http") {
                continue;
            }
            let link = links.iter().find(|l| s(l, "n").eq_ignore_ascii_case(&name));
            let exe = exe_name(&name, &id, &link.map(|l| s(l, "t")).unwrap_or_default());
            apps.push(App { name, exe, target: format!("shell:AppsFolder\\{id}") });
        }
        for l in &links {
            let (name, path, to) = (s(l, "n"), s(l, "p"), s(l, "t"));
            if to.to_lowercase().ends_with(".exe") && !apps.iter().any(|a| a.name.eq_ignore_ascii_case(&name)) {
                apps.push(App { exe: exe_name(&name, "", &to), name, target: path });
            }
        }
        apps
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

    fn resolve<'a>(want: &str, apps: &'a [App]) -> Res<&'a App> {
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

    fn open(c: &Call, args: &Value) -> Res<Did> {
        let (name, target) = (args["name"].as_str().unwrap_or(""), args["target"].as_str().unwrap_or(""));
        if name.is_empty() || !(target.starts_with("shell:AppsFolder\\") || target.to_lowercase().ends_with(".lnk")) {
            return Err("That program was not found.".into());
        }
        let before: Vec<isize> = top_windows().into_iter().filter(|&h| listed(h)).collect();
        c.act()?;
        let (verb, file) = (wide("open"), wide(target));
        if unsafe { ShellExecuteW(null_mut(), verb.as_ptr(), file.as_ptr(), null(), null(), SW_SHOWNORMAL) } as isize <= 32 {
            return Err(format!("{name} could not be started."));
        }
        let want = name.to_lowercase();
        let stem = |s: &str| s.to_lowercase().trim_end_matches(".exe").to_string();
        let exe = exe_name(name, target.trim_start_matches("shell:AppsFolder\\"), "");
        let like = |h: isize| {
            let t = text_of(h, false).to_lowercase();
            let p = program(h).map(|p| stem(&p.0)).unwrap_or_default();
            t.contains(&want) || (!p.is_empty() && (p == stem(&exe) || want.replace(' ', "").contains(&p)))
        };
        let start = Instant::now();
        let mut found = None;
        let mut new: Vec<isize> = Vec::new();
        while found.is_none() && start.elapsed() < Duration::from_secs(8) {
            c.sleep(200)?;
            new = top_windows().into_iter().filter(|&h| listed(h) && !before.contains(&h)).collect();
            found = new.iter().copied().find(|&h| like(h));
        }
        // Already open, or a window under a name of its own.
        let open = found.is_none().then(|| before.iter().copied().find(|&h| like(h))).flatten();
        let found = found.or(open).or_else(|| new.first().copied());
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
        let words: Vec<String> = args["find"].as_str().unwrap_or("").to_lowercase().split_whitespace().map(String::from).collect();
        let (mut out, mut numbered, mut text, mut left) = (Vec::new(), 0, 0, 0);
        for p in parts.iter().filter(|p| words.iter().all(|x| p.line.to_lowercase().contains(x))) {
            let room = if p.usable { numbered < SHOWN } else { text + p.line.len() <= TEXT_MAX };
            if !room {
                left += 1;
                continue;
            }
            if p.usable {
                numbered += 1;
            } else {
                text += p.line.len();
            }
            out.push(shown_line(&w, p));
        }
        if left > 0 {
            out.push(format!("{left} more not shown. Use find with a word to see them."));
        }
        if out.is_empty() {
            out.push(if words.is_empty() { "Nothing in this window can be read this way. Take a picture of it with app.picture and click with app.click.".into() } else { "Nothing in this window matches those words.".to_string() });
        }
        Ok(Did { text: format!("Window {}: {}\n{}", w.h, tidy(&w.title, 120), out.join("\n")), outside: true, ..Default::default() })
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

    // The positions in now that were not there before, counting doubles.
    fn fresh(old: &[String], now: &[String]) -> Vec<usize> {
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
        let mut out = Vec::new();
        for h in top_windows().into_iter().filter(|&h| listed(h) && pid_of(h) == w.pid && !old.windows.contains(&h)) {
            let title = text_of(h, false);
            if gate::closed_app(&w.exe, &title, &[]).is_none() {
                out.push(format!("New window {h}: {}. Use app.look on it.", tidy(&title, 120)));
            }
        }
        if unsafe { IsWindow(hw(w.h)) == 0 || IsWindowVisible(hw(w.h)) == 0 } {
            out.push("The window closed.".into());
        } else {
            let new = fresh(&old.lines, &last);
            out.extend(new.iter().take(15usize.saturating_sub(out.len())).map(|&i| format!("Now: {}", shown_line(w, &parts[i]))));
            if new.is_empty() {
                out.extend(fresh(&last, &old.lines).iter().map(|&i| format!("Gone: {}", old.lines[i])));
            }
            if new.len() > 15 {
                out.truncate(14);
                out.push("More changed. Use app.look.".into());
            }
        }
        out.truncate(15);
        Ok(if out.is_empty() { "Nothing changed.".into() } else { out.join("\n") })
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

    // One key going down or up.
    fn key_event(vk: u16, scan: u16, flags: u32) -> INPUT {
        INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: 0 } } }
    }
    fn send(events: &[INPUT]) -> Res<()> {
        let n = unsafe { SendInput(events.len() as u32, events.as_ptr(), size_of::<INPUT>() as i32) };
        if n as usize == events.len() { Ok(()) } else { Err("Windows did not take the keys.".into()) }
    }
    fn tap(vk: u16, ctrl: bool, extended: bool) -> Vec<INPUT> {
        let x = if extended { KEYEVENTF_EXTENDEDKEY } else { 0 };
        let mut v = vec![key_event(vk, 0, x), key_event(vk, 0, x | KEYEVENTF_KEYUP)];
        if ctrl {
            v.insert(0, key_event(VK_CONTROL, 0, 0));
            v.push(key_event(VK_CONTROL, 0, KEYEVENTF_KEYUP));
        }
        v
    }
    // A character as itself, whatever the keyboard layout. A line break is the Enter key.
    fn letter(ch: char) -> Vec<INPUT> {
        if ch == '\n' {
            return tap(VK_RETURN, false, false);
        }
        ch.encode_utf16(&mut [0; 2]).iter().flat_map(|&u| [key_event(0, u, KEYEVENTF_UNICODE), key_event(0, u, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP)]).collect()
    }

    fn front() -> isize {
        unsafe { GetForegroundWindow() as isize }
    }

    pub(super) fn bring_forward(c: &Call, h: isize) -> Res<()> {
        c.check()?;
        unsafe {
            if IsIconic(hw(h)) != 0 {
                ShowWindow(hw(h), SW_RESTORE);
            }
            if front() != h {
                let (me, them) = (GetCurrentThreadId(), GetWindowThreadProcessId(hw(front()), null_mut()));
                let joined = them != 0 && them != me && AttachThreadInput(me, them, 1) != 0;
                SetForegroundWindow(hw(h));
                if joined {
                    AttachThreadInput(me, them, 0);
                }
            }
        }
        for _ in 0..10 {
            if front() == h {
                return Ok(());
            }
            c.sleep(50)?;
        }
        Err("Monk AI could not bring that window to the front, so nothing was sent. Click it once, then try again.".into())
    }

    // Keys go to whatever has the keyboard, so both the window and the element are checked before every single one.
    pub(super) fn send_checked(c: &Call, w: &Win, target: &[i32], combo: bool, keys: &[Vec<INPUT>]) -> Res<()> {
        let a = auto()?;
        let walker = a.get_raw_view_walker().map_err(|_| "Monk AI could not check where the keys would go.".to_string())?;
        let aimed = || -> bool {
            let Ok(mut f) = a.get_focused_element() else { return false };
            if password(&f) {
                return false;
            }
            // A drop-down keeps the keyboard in a box inside itself.
            for _ in 0..if combo { 3 } else { 1 } {
                if f.get_runtime_id().is_ok_and(|r| r == target) {
                    return true;
                }
                let Ok(up) = walker.get_parent(&f) else { return false };
                f = up;
            }
            false
        };
        for (i, k) in keys.iter().enumerate() {
            c.check()?;
            if front() != w.h || !aimed() || front() != w.h {
                return Err(if i == 0 { "Nothing was typed: that field does not have the keyboard.".into() } else { format!("Typing stopped after {i} characters, because the keyboard moved somewhere else.") });
            }
            c.act()?;
            send(k)?;
            std::thread::sleep(Duration::from_millis(3));
        }
        Ok(())
    }

    // A field counts as one line unless it can be shown to hold more.
    fn native_multiline(el: &UIElement) -> bool {
        let Ok(h) = el.get_native_window_handle() else { return false };
        let h: isize = h.into();
        h != 0 && text_of(h, true).to_lowercase().contains("edit") && unsafe { GetWindowLongPtrW(hw(h), GWL_STYLE) } & ES_MULTILINE as isize != 0
    }

    fn plain(s: &str) -> String {
        s.replace("\r\n", "\n").replace('\r', "\n").trim_end_matches('\n').to_string()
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
            bring_forward(c, w.h)?;
            el.set_focus().map_err(|_| "Nothing was typed: that field would not take the keyboard.")?;
            c.sleep(100)?;
            let mut keys = vec![if add { tap(VK_END, true, true) } else { tap(b'A' as u16, true, false) }];
            if !add && text.is_empty() {
                keys.push(tap(VK_DELETE, false, true));
            }
            keys.extend(text.chars().map(letter));
            send_checked(c, &w, &p.rid, p.kind == "combobox", &keys)?;
        }
        c.sleep(250)?;
        done(match read() {
            Some(now) if plain(&now) == plain(&want) => format!("Typed. The field now reads \"{}\".", tidy(&now, 300)),
            Some(now) => format!("The text did not arrive as typed. The field reads \"{}\".", tidy(&now, 300)),
            None => "Typed, but the field cannot be read back. Take a picture to check.".into(),
        })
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
    const WITH_CTRL: [&str; 8] = ["ctrl+s", "ctrl+c", "ctrl+v", "ctrl+z", "ctrl+a", "ctrl+f", "ctrl+n", "ctrl+o"];

    pub(super) fn parse_key(s: &str) -> Res<Key> {
        let s: String = s.to_lowercase().chars().filter(|c| !c.is_whitespace() && *c != '_' && *c != '-').collect();
        let s = s.trim_start_matches("arrow").trim_end_matches("arrow");
        let s = match s {
            "esc" => "escape",
            "return" => "enter",
            "del" => "delete",
            other => other,
        };
        if let Some(k) = WITH_CTRL.iter().find(|k| **k == s) {
            return Ok(Key { name: k, vk: k.as_bytes()[5].to_ascii_uppercase() as u16, ctrl: true, extended: false });
        }
        let found = KEYS.iter().find(|k| k.0.replace(' ', "") == s);
        found.map(|&(name, vk, extended)| Key { name, vk, ctrl: false, extended }).ok_or_else(|| format!("That key is not allowed. Use one of: {}, {}.", KEYS.map(|k| k.0).join(", "), WITH_CTRL.join(", ")))
    }

    fn key(c: &Call, args: &Value) -> Res<Did> {
        let w = open_window(c, args)?;
        let k = parse_key(args["key"].as_str().unwrap_or(""))?;
        let old = before(c, &w)?;
        bring_forward(c, w.h)?;
        c.sleep(100)?;
        let a = auto()?;
        let mine = a.get_focused_element().is_ok_and(|f| f.get_process_id().is_ok_and(|p| p == w.pid || p == w.app_pid) && !password(&f));
        if front() != w.h || !mine {
            return Err("Nothing was sent: the keyboard is not in that window, or it is in a password box.".into());
        }
        c.act()?;
        send(&tap(k.vk, k.ctrl, k.extended))?;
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

    fn scale(w: i32, h: i32) -> f64 {
        (LONG_SIDE as f64 / w.max(h) as f64).min(1.0)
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

    // Shrinks by averaging, and drops the fourth byte.
    fn shrink(bgra: &[u8], w: usize, h: usize, nw: usize, nh: usize) -> Vec<u8> {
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
        out.write_image_data(&rgb).and_then(|()| out.finish()).map_err(|_| "Monk AI could not save the picture.")?;
        lock(&PICTURES).insert(w.h, (wide_px, high, s));
        done(json!({ "file": path, "width": nw, "height": nh, "scale": s }).to_string())
    }

    fn cursor() -> (i32, i32) {
        let mut p = POINT { x: 0, y: 0 };
        unsafe { GetCursorPos(&mut p) };
        (p.x, p.y)
    }

    fn click(c: &Call, args: &Value) -> Res<Did> {
        let w = open_window(c, args)?;
        let (x, y) = (num(args, "x")?, num(args, "y")?);
        let seen = lock(&PICTURES).get(&w.h).copied();
        let Some((pw, ph, s)) = seen else { return Err("Take a picture of the window first.".into()) };
        bring_forward(c, w.h)?;
        c.sleep(200)?;
        let old = before(c, &w)?;
        let r = rect(w.h)?;
        if (r.right - r.left, r.bottom - r.top) != (pw, ph) {
            return Err("The window changed size since the picture. Take a new one.".into());
        }
        let at = (r.left + ((x as f64 + 0.5) / s) as i32, r.top + ((y as f64 + 0.5) / s) as i32);
        if x < 0 || y < 0 || at.0 >= r.right || at.1 >= r.bottom {
            return Err("That point is outside the picture.".into());
        }
        let was = cursor();
        c.sleep(150)?;
        let moved = || "Your mouse moved, so Monk AI did not go on. Check the window before trying again.".to_string();
        if cursor() != was {
            return Err(moved());
        }
        unsafe { SetCursorPos(at.0, at.1) };
        c.sleep(60)?;
        if cursor() != at {
            return Err(moved());
        }
        let under = unsafe { WindowFromPoint(POINT { x: at.0, y: at.1 }) } as isize;
        let top = root(under, GA_ROOT);
        if front() != w.h || pid_of(top) != w.pid || !(top == w.h || popups(&w).any(|p| p == top)) {
            unsafe { SetCursorPos(was.0, was.1) };
            return Err("Another window is in the way at that point, so nothing was clicked.".into());
        }
        if auto()?.element_from_point(uiautomation::types::Point::new(at.0, at.1)).is_ok_and(|e| password(&e)) {
            unsafe { SetCursorPos(was.0, was.1) };
            return Err("Password boxes are closed to jobs.".into());
        }
        // Left-handed setups swap the buttons.
        let (down, up) = if unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0 { (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP) } else { (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP) };
        let button = |f| INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi: MOUSEINPUT { dx: 0, dy: 0, mouseData: 0, dwFlags: f, time: 0, dwExtraInfo: 0 } } };
        c.act()?;
        if cursor() != at {
            return Err(moved());
        }
        send(&[button(down), button(up)])?;
        c.sleep(80)?;
        if cursor() != at {
            return Err("Your mouse moved during the click. Check the window before going on.".into());
        }
        unsafe { SetCursorPos(was.0, was.1) };
        done(changes(c, &w, &old)?)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn app(name: &str) -> App {
            App { name: name.into(), exe: format!("{name}.exe"), target: name.into() }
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
            assert_eq!(apps[6].target, "C:\\m\\Paint.lnk");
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

        // ---- Real programs, started here. Run with: cargo test agent::apps -- --ignored --test-threads=1

        const NO: &dyn Fn() -> bool = &|| false;

        fn titled(title: &str) -> Option<isize> {
            top_windows().into_iter().find(|&h| listed(h) && text_of(h, false) == title)
        }

        // Starts a program through app.open, and ends only that process again, also when the test fails.
        struct Started {
            h: isize,
            pid: u32,
        }
        impl Started {
            fn new(name: &str) -> Started {
                assert!(titled(name).is_none(), "{name} is already open. Close it first: this test only touches what it starts.");
                let mut args = json!({ "app": name });
                let app = facts("app.open", &mut args).unwrap().unwrap();
                println!("facts: {app:?} {args}");
                println!("{}", go("app.open", &args, NO).unwrap().text);
                std::thread::sleep(Duration::from_millis(1500));
                let h = titled(name).expect("no window");
                Started { h, pid: program(h).unwrap().1 }
            }
        }
        impl Drop for Started {
            fn drop(&mut self) {
                let _ = std::process::Command::new("taskkill").args(["/F", "/PID", &self.pid.to_string()]).output();
            }
        }

        fn looked(h: isize) -> String {
            let t = go("app.look", &json!({ "window": h }), NO).unwrap().text;
            println!("{t}");
            t
        }
        // The number in front of the line that ends like this.
        fn nth(look: &str, end: &str) -> i64 {
            look.lines().find(|l| l.split_once(' ').is_some_and(|(_, rest)| rest == end)).unwrap_or_else(|| panic!("no {end}")).split(' ').next().unwrap().parse().unwrap()
        }
        fn act(action: &str, mut args: Value) -> Res<String> {
            facts(action, &mut args)?;
            let d = go(action, &args, NO)?;
            println!("{action} {args}\n{}", d.text);
            Ok(d.text)
        }

        #[test]
        #[ignore]
        fn calculator_adds_and_is_pictured_and_clicked() {
            let calc = Started::new("Calculator");
            let mut args = json!({ "window": calc.h });
            let app = facts("app.look", &mut args).unwrap().unwrap();
            println!("{app:?}");
            assert!(!app.0.eq_ignore_ascii_case("ApplicationFrameHost.exe"));
            let seen = looked(calc.h);
            for b in ["Clear", "Four", "Seven", "Plus", "Three", "Eight", "Equals"] {
                let name = if b == "Clear" && !seen.contains("\"Clear\"") { "Clear entry" } else { b };
                act("app.press", json!({ "window": calc.h, "n": nth(&seen, &format!("button \"{name}\"")) })).unwrap();
            }
            assert!(looked(calc.h).contains("Display is 85"));
            assert!(list().unwrap().text.contains("Calculator"));

            let pic: Value = serde_json::from_str(&act("app.picture", json!({ "window": calc.h })).unwrap()).unwrap();
            let file = pic["file"].as_str().unwrap();
            let bytes = std::fs::read(file).unwrap();
            assert!(bytes.starts_with(b"\x89PNG") && pic["width"].as_u64().unwrap() <= 1280);

            // Click "One" where the list of elements says it is, translated into picture pixels.
            let h = calc.h;
            let (x, y) = run(NO, 20, move |c| {
                let w = window(c, h as i64)?;
                let p = snapshot(c, &w, None)?.into_iter().find(|p| p.name == "One").ok_or("no One")?;
                let b = p.el.get_bounding_rectangle().map_err(|e| e.to_string())?;
                let (r, s) = (rect(h)?, pic["scale"].as_f64().unwrap());
                Ok(((((b.get_left() + b.get_right()) / 2 - r.left) as f64 * s) as i64, (((b.get_top() + b.get_bottom()) / 2 - r.top) as f64 * s) as i64))
            })
            .unwrap();
            let said = act("app.click", json!({ "window": calc.h, "x": x, "y": y }));
            println!("click: {said:?}");
            assert!(said.unwrap().contains("Display is 1"));
        }

        #[test]
        #[ignore]
        fn typing_goes_only_where_it_was_meant() {
            let map = Started::new("Character Map");
            let seen = looked(map.h);
            let view = nth(&seen, "checkbox \"Advanced view\" (off)");
            assert!(act("app.press", json!({ "window": map.h, "n": view })).unwrap().contains("\"Advanced view\" (on)"));
            assert!(act("app.press", json!({ "window": map.h, "n": view })).unwrap().contains("\"Advanced view\" (off)"));
            let seen = looked(map.h);
            let line = seen.lines().find(|l| l.contains("field \"Characters to copy")).expect("no field");
            let n: i64 = line.split(' ').next().unwrap().parse().unwrap();
            assert!(act("app.type", json!({ "window": map.h, "n": n, "text": "abc" })).unwrap().contains("reads \"abc\""));
            assert!(act("app.type", json!({ "window": map.h, "n": n, "text": "def", "add": true })).unwrap().contains("reads \"abcdef\""));
            assert!(act("app.type", json!({ "window": map.h, "n": n, "text": "x\ny" })).is_err());

            // By keys, into the field that has the keyboard.
            let h = map.h;
            let keyed = run(NO, 20, move |c| {
                let w = window(c, h as i64)?;
                let p = find(c, &w, n)?;
                bring_forward(c, h)?;
                p.el.set_focus().map_err(|e| e.to_string())?;
                c.sleep(200)?;
                send_checked(c, &w, &p.rid, false, &[tap(VK_END, true, true), letter('g'), letter('é')])?;
                c.sleep(300)?;
                Ok(value_of(&p.el))
            });
            println!("keys: {keyed:?}");
            assert_eq!(plain(&keyed.unwrap().unwrap()), "abcdefgé");
            assert!(act("app.key", json!({ "window": map.h, "key": "backspace" })).is_ok());
            assert!(looked(map.h).contains("= \"abcdefg\""));

            // Another window in front: nothing may be typed, neither there nor into the field.
            let calc = Started::new("Calculator");
            let c_h = calc.h;
            run(NO, 10, move |c| bring_forward(c, c_h)).unwrap();
            assert_ne!(front(), map.h);
            let calc_before = looked(calc.h);
            let refused = run(NO, 20, move |c| {
                let w = window(c, h as i64)?;
                let p = find(c, &w, n)?;
                send_checked(c, &w, &p.rid, false, &[letter('7'), letter('7')])
            });
            println!("refused: {refused:?}");
            assert!(refused.unwrap_err().starts_with("Nothing was typed"));
            std::thread::sleep(Duration::from_millis(500));
            assert!(looked(map.h).contains("= \"abcdefg\""));
            assert_eq!(looked(calc.h), calc_before);
        }
    }
}
