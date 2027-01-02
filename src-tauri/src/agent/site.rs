// Websites in a window that belongs to Monk AI, read as text. The user signs in there; a job never types a password.
// The pages are hostile: the window has no capability, what its script says is only text, and where it may go is checked here.
// go, facts and host wait for the window, so they must never run on the main thread.
use std::borrow::Cow;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tauri::webview::{NewWindowResponse, PageLoadEvent, PermissionResponse};
use tauri::{AppHandle, Manager, Url, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent};

use super::{Did, gate};

const LABEL: &str = "site";
const AWAY: f64 = -20_000.0;
const SCRIPT: &str = include_str!("site.js");
const TEXT_MAX: usize = 6000;
const SHORT_MAX: usize = 2500;
const ANSWER_MAX: usize = 3_000_000;
const NO_PAGE: &str = "No page is open. Use site.open first.";

type Stop<'a> = &'a dyn Fn() -> bool;

pub struct Site {
    pub app: AppHandle,
    // Sites the user closed to jobs (db.closed()), so a redirect cannot lead there.
    pub closed: Arc<Mutex<Vec<String>>>,
    dir: PathBuf,
    key: String,
    loading: Arc<AtomicBool>,
    refused: Arc<Mutex<Option<&'static str>>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// The address as it will be opened: https unless it says otherwise, and only web addresses.
fn address(s: &str) -> Result<Url, String> {
    let s = s.trim();
    let no = || "That is not a web address.".to_string();
    // "example.com:8080" has no scheme, "mailto:x" has one.
    let scheme = s.split_once(':').is_some_and(|(a, b)| !a.contains(['.', '/']) && !b.starts_with(|c: char| c.is_ascii_digit()));
    let mut u = Url::parse(&if scheme || s.contains("://") { s.to_string() } else { format!("https://{s}") }).map_err(|_| no())?;
    if !["http", "https"].contains(&u.scheme()) || !u.username().is_empty() || u.password().is_some() {
        return Err(no());
    }
    let host = u.host_str().ok_or_else(no)?.to_string();
    if host.ends_with('.') {
        u.set_host(Some(host.trim_end_matches('.'))).map_err(|_| no())?;
    }
    Ok(u)
}

// Why the window may not go there, by its name. Where the name points is checked at the connection itself (proxy.rs).
fn refuses(u: &Url, closed: &[String]) -> Option<&'static str> {
    if u.scheme() == "about" && ["blank", "srcdoc"].contains(&u.path()) {
        return None;
    }
    if !["http", "https"].contains(&u.scheme()) || !u.username().is_empty() || u.password().is_some() {
        return Some("Only web addresses are open to jobs.");
    }
    // "localhost." is localhost too.
    gate::closed_host(u.host_str().unwrap_or("").trim_end_matches('.'), closed)
}

fn number(v: &Value) -> usize {
    v.as_u64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())).unwrap_or(0) as usize
}

fn cut(s: &str, n: usize) -> String {
    match s.char_indices().nth(n) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.into(),
    }
}

// Long lines in pieces, so a search returns the right sentences and "from" can go on inside a paragraph.
fn pieces(line: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = line;
    while let Some((end, _)) = rest.char_indices().nth(400) {
        let head = &rest[..end];
        let at = head.rfind(". ").map(|i| i + 1).filter(|i| *i > head.len() / 2).or_else(|| head.rfind(' ')).filter(|i| *i > 0).unwrap_or(end);
        out.push(&rest[..at]);
        rest = rest[at..].trim_start();
    }
    out.push(rest);
    out
}

fn words(s: &str) -> Vec<String> {
    s.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| w.chars().count() > 1).map(String::from).collect()
}

fn entry(t: &Value) -> String {
    let s = |k: &str| t[k].as_str().unwrap_or("");
    let mut out = format!("[{}] {} {}", number(&t["n"]), cut(s("kind"), 10), cut(s("name"), 80));
    match s("kind") {
        "field" if !s("value").is_empty() => out += &format!(" = \"{}\"", cut(s("value"), 60)),
        "select" => out += &format!(" = {} (choices: {})", cut(s("value"), 40), cut(s("options"), 150)),
        "checkbox" => out += &format!(" ({})", cut(s("value"), 3)),
        _ => {}
    }
    out
}

// What the script saw, as short text: title, address, the part of the text asked for, then numbered things to use.
fn shorten(page: &Value, url: &str, find: &str, from: usize, max: usize) -> String {
    let list = |k: &str| page[k].as_array().map(Vec::as_slice).unwrap_or_default();
    // (the line it is from, the piece)
    let text: Vec<(usize, &str)> = list("lines").iter().enumerate().flat_map(|(i, l)| pieces(l.as_str().unwrap_or("")).into_iter().map(move |p| (i, p))).collect();
    let mut out = format!("{}\n{}\n\n", cut(page["title"].as_str().unwrap_or(""), 150), cut(url, 200));
    let mut room = (max * 2 / 3).saturating_sub(out.len());
    let wanted = words(find);
    let mut shown = vec![false; text.len()];
    let mut take = |i: usize, shown: &mut [bool]| {
        let Some(t) = text.get(i) else { return false };
        if !shown[i] && t.1.len() < room {
            shown[i] = true;
            room -= t.1.len() + 1;
        }
        shown[i]
    };
    let mut more = None;
    if wanted.is_empty() {
        let mut i = from.min(text.len());
        while take(i, &mut shown) {
            i += 1;
        }
        more = (i < text.len()).then_some(i);
    } else {
        let mut hits: Vec<(usize, usize)> = text
            .iter()
            .enumerate()
            .filter_map(|(i, t)| {
                let l = t.1.to_lowercase();
                let score = wanted.iter().filter(|w| l.contains(*w)).count() * 2;
                // A piece with a figure in it more often holds the answer.
                (score > 0).then(|| (score + usize::from(l.contains(|c: char| c.is_ascii_digit())), i))
            })
            .collect();
        hits.sort_by_key(|h| (usize::MAX - h.0, h.1));
        for (_, i) in hits {
            take(i, &mut shown);
            take(i + 1, &mut shown);
            take(i.saturating_sub(1), &mut shown);
        }
        if !shown.contains(&true) {
            out += "Those words are not in the text of this page.\n";
        }
    }
    let mut last = None;
    for (i, t) in text.iter().enumerate().filter(|(i, _)| shown[*i]) {
        if last.is_some_and(|l| l + 1 != i) {
            out += "…\n";
        }
        out += t.1;
        out.push('\n');
        last = Some(i);
    }
    if let Some(i) = more {
        out += &format!("(More text: site.read with from={i}.)\n");
    }

    let lines: HashSet<usize> = text.iter().zip(&shown).filter(|(_, s)| **s).map(|(t, _)| t.0).collect();
    // Rank: what was asked for, then boxes and buttons (content first), links in the shown text, and last other links.
    let mut things: Vec<(u8, usize, String)> = list("things")
        .iter()
        .filter_map(|t| {
            let name = t["name"].as_str().unwrap_or("").to_lowercase();
            let (link, main) = (t["kind"] == "link", t["main"] == true);
            let near = lines.contains(&number(&t["line"]));
            let rank = if wanted.iter().any(|w| name.contains(w)) {
                0
            } else if !link && main {
                1
            } else if !link {
                2
            } else if near && main {
                3
            } else if near || (wanted.is_empty() && from == 0) {
                4
            } else {
                return None;
            };
            (!link || !name.is_empty()).then(|| (rank, number(&t["n"]), entry(t)))
        })
        .collect();
    things.sort_by_key(|t| (t.0, t.1));
    let mut room = max.saturating_sub(out.len() + 100);
    let mut picked: Vec<(usize, String)> = things
        .into_iter()
        .filter_map(|(_, n, e)| {
            (e.len() < room).then(|| {
                room -= e.len() + 1;
                (n, e)
            })
        })
        .collect();
    picked.sort_by_key(|p| p.0);
    if !picked.is_empty() {
        out += "\nThings to use:\n";
    }
    for (_, e) in &picked {
        out += e;
        out.push('\n');
    }
    let left = list("things").len() - picked.len();
    if left > 0 {
        out += &format!("({left} more things not shown; site.read with find shows matching ones.)\n");
    }
    out
}

// show() also makes a window the active one, and with Monk AI in front that takes the keyboard from the user.
fn show_quietly(w: &WebviewWindow) -> Result<(), String> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{SW_SHOWNOACTIVATE, ShowWindow};
        let h = w.hwnd().map_err(|e| e.to_string())?;
        unsafe { ShowWindow(h.0 as _, SW_SHOWNOACTIVATE) };
        Ok(())
    }
    #[cfg(not(windows))]
    w.show().map_err(|e| e.to_string())
}

// The user really went to it. Windows also reports a focus that only Monk AI itself knows about.
fn in_front(_w: &WebviewWindow) -> bool {
    #[cfg(windows)]
    return _w.hwnd().is_ok_and(|h| unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow() } as isize == h.0 as isize);
    #[cfg(not(windows))]
    true
}

impl Site {
    // data_dir: the app's data folder (MONK_DATA_DIR in a test copy), as lib.rs has it. The sign-ins are kept under it.
    pub fn new(app: AppHandle, data_dir: PathBuf) -> Site {
        Site { app, closed: Default::default(), dir: data_dir.join("browser"), key: format!("__monk{:x}", rand::random::<u64>()), loading: Default::default(), refused: Default::default() }
    }

    // A window the user closed does not count, also if something only hid it. On Linux it is never shown, see open().
    fn window(&self) -> Option<WebviewWindow> {
        self.app.get_webview_window(LABEL).filter(|w| cfg!(target_os = "linux") || w.is_visible().unwrap_or(false))
    }

    // No job needs the page any more. It went on running out of sight: one animated page took more than a whole processor core
    // and slowed the chat down (owner, 2027-01-01). Sign-ins are on disk and stay. A window the user brought in is theirs.
    pub fn rest(&self) {
        let Some(w) = self.app.get_webview_window(LABEL) else { return };
        let away = w.outer_position().is_ok_and(|p| p.x < -10_000);
        // On a Mac it may stand in view without the user having asked for it.
        if away || cfg!(target_os = "linux") || (cfg!(target_os = "macos") && !w.is_focused().unwrap_or(false)) {
            let _ = w.destroy();
        }
    }

    // Delete everything: cookies, sign-ins and history of the jobs' browser.
    pub fn wipe(&self) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        if self.app.get_webview_window(LABEL).is_none() {
            // The data is kept by identifier there, and only a window can clear it. This one is never shown.
            let blank = Url::parse("about:blank").map_err(|e| e.to_string())?;
            WebviewWindowBuilder::new(&self.app, LABEL, WebviewUrl::External(blank)).visible(false).profile_identifier(*b"monk-ai-browser1").build().map_err(|e| e.to_string())?;
        }
        if let Some(w) = self.app.get_webview_window(LABEL) {
            let cleared = w.clear_all_browsing_data().map_err(|e| e.to_string());
            std::thread::sleep(Duration::from_millis(500));
            let _ = w.destroy();
            cleared?;
        }
        // The browser's own programs hold the files for a moment after the window is gone.
        for _ in 0..50 {
            match std::fs::remove_dir_all(&self.dir) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => std::thread::sleep(Duration::from_millis(100)),
                _ => return Ok(()),
            }
        }
        Err("The sign-ins of the Monk AI browser could not be deleted. Close Monk AI and try again.".into())
    }

    pub fn host(&self) -> String {
        let url = self.window().and_then(|w| w.url().ok()).filter(|u| ["http", "https"].contains(&u.scheme()));
        url.and_then(|u| u.host_str().map(|h| h.trim_end_matches('.').to_lowercase())).unwrap_or_default()
    }

    // Runs one op of site.js. The answer is data from a hostile page: bounded, and never run.
    fn ask(&self, w: &WebviewWindow, op: &str, arg: Value, stop: Stop) -> Result<Value, String> {
        let (tx, rx) = mpsc::channel();
        let key = &self.key;
        w.eval_with_callback(format!("window.{key}?window.{key}({},{arg}):null", json!(op)), move |r| drop(tx.send(r))).map_err(|e| e.to_string())?;
        for _ in 0..50 {
            if stop() {
                return Err("Stopped.".into());
            }
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(r) if r.len() > ANSWER_MAX => return Err("That page is too big to read.".into()),
                Ok(r) => {
                    let v: Value = serde_json::from_str::<String>(&r).ok().and_then(|s| serde_json::from_str(&s).ok()).ok_or("The page cannot be read yet. Try site.read again.")?;
                    return match v["error"].as_str() {
                        Some(e) => Err(cut(e, 300)),
                        None => Ok(v),
                    };
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(_) => break,
            }
        }
        Err("The page did not answer. A message box may be open in the Monk AI browser.".into())
    }

    // Waits until the page is loaded and quiet. old: the document before; fresh: another one has to replace it.
    fn settle(&self, w: &WebviewWindow, old: &Value, fresh: bool, max: Duration, stop: Stop) -> Result<(), String> {
        let start = Instant::now();
        loop {
            std::thread::sleep(Duration::from_millis(100));
            if stop() {
                return Err("Stopped.".into());
            }
            let t = start.elapsed();
            let state = self.ask(w, "state", Value::Null, stop).ok();
            let new = state.as_ref().is_some_and(|s| s["id"] != *old);
            let loading = self.loading.load(SeqCst);
            let refused = *lock(&self.refused);
            if let Some(why) = refused.filter(|_| !new && t > Duration::from_millis(500)) {
                return Err(why.into());
            }
            let there = new || !fresh;
            match &state {
                Some(s) if there && !loading && s["ready"] == "complete" && s["quiet"].as_u64() >= Some(500) && s["busy"] == 0 && t >= Duration::from_millis(600) => return Ok(()),
                None if !loading && t > Duration::from_secs(5) => return Err("The page did not load. Check the address.".into()),
                _ => {}
            }
            if t >= max {
                // Slow or never quiet: what is there is read, unless nothing new came at all.
                return if state.is_some() && there { Ok(()) } else { Err("The page did not load in time.".into()) };
            }
        }
    }

    fn open(&self, url: Url) -> Result<WebviewWindow, String> {
        self.loading.store(true, SeqCst);
        if let Some(w) = self.window() {
            w.navigate(url).map_err(|e| e.to_string())?;
            return Ok(w);
        }
        if let Some(hidden) = self.app.get_webview_window(LABEL) {
            let _ = hidden.destroy();
            for _ in 0..100 {
                if self.app.get_webview_window(LABEL).is_none() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        let (closed, loading, refused) = (self.closed.clone(), self.loading.clone(), self.refused.clone());
        let (app, closed_new, done, opening) = (self.app.clone(), self.closed.clone(), self.loading.clone(), self.loading.clone());
        let download = (self.refused.clone(), self.loading.clone());
        let port = super::proxy::port()?;
        let b = WebviewWindowBuilder::new(&self.app, LABEL, WebviewUrl::External(url))
            .title("Monk AI browser")
            // Wide enough that sites show their full layout, search boxes included.
            .inner_size(1280.0, 850.0)
            // It is shown only after it was moved off the screen, below.
            .visible(false)
            // The user may be typing somewhere else while a job works.
            .focused(false)
            // Windows itself gave it the keyboard when no other window of Monk AI was open (seen 2027-01-01). Now only a click
            // in the taskbar can.
            .focusable(false)
            .data_directory(self.dir.clone())
            .initialization_script(SCRIPT.replace("__KEY__", &self.key))
            .on_navigation(move |u| match refuses(u, &lock(&closed)) {
                None => {
                    if u.scheme() != "about" {
                        loading.store(true, SeqCst);
                    }
                    true
                }
                Some(why) => {
                    *lock(&refused) = Some(why);
                    loading.store(false, SeqCst);
                    false
                }
            })
            .on_page_load(move |_, p| {
                if matches!(p.event(), PageLoadEvent::Finished) {
                    done.store(false, SeqCst);
                }
            })
            // A new tab or pop-up opens in this window instead.
            .on_new_window(move |u, _| {
                if u.scheme() != "about" && refuses(&u, &lock(&closed_new)).is_none() {
                    let app = app.clone();
                    opening.store(true, SeqCst);
                    // Not from inside the webview's own handler.
                    tauri::async_runtime::spawn(async move {
                        if let Some(w) = app.get_webview_window(LABEL) {
                            let _ = w.navigate(u);
                        }
                    });
                }
                NewWindowResponse::Deny
            })
            .on_download(move |_, _| {
                *lock(&download.0) = Some("Monk AI does not download files.");
                download.1.store(false, SeqCst);
                false
            })
            .on_permission_request(|_, _| PermissionResponse::Deny)
            // The app's own pages must never load here, not even in a frame: from their address Tauri commands are allowed.
            .on_web_resource_request(|_, response| {
                *response.status_mut() = tauri::http::StatusCode::FORBIDDEN;
                *response.body_mut() = Cow::Borrowed(&[]);
            });
        // These replace the ones wry sets, so its own stand first. Without the third, addresses of this computer skip the proxy.
        #[cfg(windows)]
        let b = b.additional_browser_args(&format!(
            "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection --proxy-server=http://127.0.0.1:{port} --proxy-bypass-list=<-loopback> --force-webrtc-ip-handling-policy=disable_non_proxied_udp"
        ));
        #[cfg(not(windows))]
        let b = b.proxy_url(Url::parse(&format!("http://127.0.0.1:{port}")).map_err(|e| e.to_string())?);
        // macOS keeps website data by identifier, not by folder (macOS 14 and later).
        #[cfg(target_os = "macos")]
        let b = b.profile_identifier(*b"monk-ai-browser1");
        let w = b.build().map_err(|e| format!("The Monk AI browser did not open: {e}"))?;
        // Linux decides itself where a window goes, and Wayland does not even tell, so there it is never shown.
        // shortcut: no signing in to sites on Linux, until there is a safe way to bring the window in.
        if cfg!(target_os = "linux") {
            return Ok(w);
        }
        let closing = w.clone();
        // lib.rs only hides a window that is closed; this one goes away.
        w.on_window_event(move |e| {
            match e {
                WindowEvent::CloseRequested { .. } => drop(closing.destroy()),
                WindowEvent::Focused(true) if in_front(&closing) && closing.outer_position().is_ok_and(|p| p.x < -10_000) => {
                    let _ = closing.set_focusable(true);
                    let _ = closing.show();
                    let _ = closing.center();
                }
                _ => {}
            }
        });
        // Outside the screen, so nothing pops up while a job works. A click on it in the taskbar brings it in, to sign in.
        // Not with position() above: a place on no screen is ignored there, and the window came up in view (2027-01-01).
        let away = w.set_position(tauri::LogicalPosition::new(AWAY, AWAY)).is_ok() && w.outer_position().is_ok_and(|p| p.x < -10_000);
        // On a Mac it may show until this was tried there (owner, 2027-01-01; see MAY_SHOW in mac.rs).
        if !away && !cfg!(target_os = "macos") {
            let _ = w.destroy();
            return Err("The Monk AI browser could not stay off the screen, so it was not opened.".into());
        }
        show_quietly(&w)?;
        Ok(w)
    }

    // The page as text. A redirect or a script can end up anywhere, so the place is checked again before any of it is used.
    fn read(&self, w: &WebviewWindow, find: &str, from: usize, max: usize, stop: Stop) -> Result<String, String> {
        let url = w.url().map_err(|e| e.to_string())?;
        let why = refuses(&url, &lock(&self.closed));
        if let Some(why) = why {
            if let Ok(blank) = Url::parse("about:blank") {
                let _ = w.navigate(blank);
            }
            return Err(why.into());
        }
        let page = self.ask(w, "snap", Value::Null, stop)?;
        Ok(shorten(&page, url.as_str(), find, from, max))
    }

    pub fn facts(&self, action: &str, args: &mut Value) -> Result<(), String> {
        match action {
            "site.open" => args["url"] = json!(address(args["url"].as_str().unwrap_or(""))?.as_str()),
            "site.press" | "site.type" => {
                let n = number(&args["n"]);
                let enter = action == "site.type" && (args["enter"] == true || args["enter"] == "true");
                // Nothing the model says about the thing counts.
                for k in ["name", "kind", "url"] {
                    args.as_object_mut().and_then(|a| a.remove(k));
                }
                let w = self.window().ok_or(NO_PAGE)?;
                let f = self.ask(&w, "facts", json!({ "n": n, "enter": enter }), &|| false)?;
                args["n"] = json!(n);
                args["enter"] = json!(enter);
                args["name"] = json!(f["name"].as_str().unwrap_or(""));
                args["kind"] = json!(f["kind"].as_str().unwrap_or(""));
                if let Some(u) = f["url"].as_str() {
                    args["url"] = json!(u);
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub fn go(&self, action: &str, args: &Value, stop: Stop) -> Result<Did, String> {
        let s = |k: &str| args[k].as_str().unwrap_or("");
        *lock(&self.refused) = None;
        let mut max = SHORT_MAX;
        let mut asked = String::new();
        let w = match action {
            "site.open" => {
                max = TEXT_MAX;
                let url = address(s("url"))?;
                let why = refuses(&url, &lock(&self.closed));
                if let Some(why) = why {
                    return Err(why.into());
                }
                let old = self.window().and_then(|w| Some((w.url().ok()?, self.ask(&w, "state", Value::Null, stop).ok()?["id"].clone())));
                // Only a jump inside the page keeps the same document.
                let page = |u: &Url| u.as_str().split('#').next().unwrap_or("").to_string();
                let fresh = old.as_ref().is_some_and(|(u, _)| url.fragment().is_none() || page(u) != page(&url));
                let jump = old.is_some() && !fresh;
                let w = self.open(url)?;
                if jump {
                    // Moving inside a page never reports "loaded".
                    std::thread::sleep(Duration::from_millis(300));
                    self.loading.store(false, SeqCst);
                }
                self.settle(&w, &old.map_or(Value::Null, |o| o.1), fresh, Duration::from_secs(20), stop)?;
                w
            }
            "site.read" => {
                max = TEXT_MAX;
                self.window().ok_or(NO_PAGE)?
            }
            "site.press" | "site.type" | "site.back" => {
                let w = self.window().ok_or(NO_PAGE)?;
                let id = self.ask(&w, "state", Value::Null, stop)?["id"].clone();
                if action == "site.back" {
                    self.ask(&w, "back", Value::Null, stop)?;
                } else {
                    let mut a = args.clone();
                    a["do"] = json!(if action == "site.press" { "press" } else { "type" });
                    asked = self.ask(&w, "act", a, stop)?["asked"].as_str().unwrap_or("").into();
                }
                self.settle(&w, &id, false, Duration::from_secs(10), stop)?;
                // A box that came up a moment after the press.
                if let Some(a) = self.ask(&w, "state", Value::Null, stop).ok().as_ref().and_then(|s| s["asked"].as_str()).filter(|a| !a.is_empty()) {
                    asked = a.into();
                }
                w
            }
            _ => return Err("Jobs cannot do that.".into()),
        };
        let mut text = self.read(&w, s("find"), number(&args["from"]), max, stop)?;
        if !asked.is_empty() {
            text = format!("The page showed a message box: \"{}\". Monk AI answered no.\n{text}", cut(&asked, 150));
        }
        Ok(Did { text, outside: true, changed: false })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A real page in the real window, on a display of its own: xvfb-run -a <test program> unseen_on_linux --ignored
    #[test]
    #[ignore]
    #[cfg(target_os = "linux")]
    fn unseen_on_linux() {
        use x11rb::{connection::Connection, protocol::xproto::{ConnectionExt, MapState}};
        let mut context: tauri::Context = tauri::generate_context!();
        context.config_mut().app.windows.clear();
        let app = tauri::Builder::default().any_thread().build(context).unwrap();
        let dir = std::env::temp_dir().join(format!("monk-site-{:x}", rand::random::<u64>()));
        let site = Site::new(app.handle().clone(), dir.clone());
        // Something on this computer that a page must not reach.
        let own = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = own.local_addr().unwrap().port();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let h = hits.clone();
        std::thread::spawn(move || own.incoming().for_each(|_| {
            h.fetch_add(1, SeqCst);
        }));
        let over = Arc::new(AtomicBool::new(false));
        let end = over.clone();
        let looks = std::thread::spawn(move || {
            let (x, screen) = x11rb::connect(None).unwrap();
            let (root, mut seen, mut n) = (x.setup().roots[screen].root, 0, 0);
            while !end.load(SeqCst) {
                for w in x.query_tree(root).unwrap().reply().unwrap().children {
                    let shown = x.get_window_attributes(w).unwrap().reply().is_ok_and(|a| a.map_state != MapState::UNMAPPED);
                    // GTK keeps a helper of one pixel at -100, -100, where nobody can see it.
                    if let Some(g) = x.get_geometry(w).unwrap().reply().ok().filter(|g| shown && g.x + g.width as i16 > 0 && g.y + g.height as i16 > 0) {
                        seen += 1;
                        println!("look {n}: {} {} {} {}", g.x, g.y, g.width, g.height);
                    }
                }
                n += 1;
                std::thread::sleep(Duration::from_millis(10));
            }
            (seen, n)
        });
        let handle = app.handle().clone();
        let job = std::thread::spawn(move || {
            let go = |action: &str, args: Value| site.go(action, &args, &|| false).map(|d| d.text);
            let first = go("site.open", json!({ "url": "https://example.com" }));
            println!("{first:?}");
            let mut press = json!({ "n": 1 });
            let facts = site.facts("site.press", &mut press);
            println!("{facts:?} {press}");
            let w = site.window();
            if let Some(w) = &w {
                for host in ["127.0.0.1", "localhost", "[::1]", "localtest.me"] {
                    let _ = w.eval(format!("fetch('http://{host}:{port}/',{{mode:'no-cors'}}).catch(()=>{{}});new Image().src='http://{host}:{port}/i'"));
                }
            }
            std::thread::sleep(Duration::from_secs(3));
            let named = go("site.open", json!({ "url": format!("http://localtest.me:{port}/") }));
            println!("{named:?}");
            let next = go("site.open", json!({ "url": "https://news.ycombinator.com" }));
            println!("{}", next.as_ref().map_or_else(|e| e.clone(), |t| t.chars().take(500).collect()));
            handle.exit(0);
            (first, press, next)
        });
        app.run_return(|_, _| {});
        let (first, press, next) = job.join().unwrap();
        over.store(true, SeqCst);
        let (seen, n) = looks.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
        println!("windows on the screen {seen} in {n} looks, reached this computer {} times", hits.load(SeqCst));
        assert!(first.unwrap().contains("Example Domain") && press["kind"] == "link" && next.unwrap().contains("Hacker News"));
        assert_eq!((seen, hits.load(SeqCst)), (0, 0));
    }

    #[test]
    fn addresses() {
        let ok = |s: &str| address(s).unwrap().to_string();
        assert_eq!(ok(" Example.com/a?q=1 "), "https://example.com/a?q=1");
        assert_eq!(ok("http://example.com."), "http://example.com/");
        assert_eq!(ok("example.com:8080/x"), "https://example.com:8080/x");
        for bad in ["", "mailto:a@b.com", "javascript:alert(1)", "file:///c:/x", "ftp://x.com", "https://a.com@b.com/", "data:text/html,x"] {
            assert!(address(bad).is_err(), "{bad}");
        }
        let no = |s: &str| refuses(&Url::parse(s).unwrap(), &["evil.test".into()]).is_some();
        for u in ["http://localhost./", "http://tauri.localhost/", "tauri://localhost/", "http://127.1/", "http://[::1]/", "http://192.168.0.1/", "https://sub.evil.test/", "https://www.paypal.com/", "file:///x", "monkai://x", "data:text/html,x", "about:config"] {
            assert!(no(u), "{u}");
        }
        assert!(!no("https://example.org/") && !no("about:blank") && !no("about:srcdoc"));
    }

    #[test]
    fn long_pages_are_shortened() {
        let mut lines: Vec<Value> = (0..300).map(|i| json!(format!("Paragraph {i} about other things."))).collect();
        lines[250] = json!(format!("{}The height of the mountain is 5,895 m.", "Filler sentence. ".repeat(100)));
        let things: Vec<Value> = (1..=400).map(|n| json!({ "n": n, "kind": "link", "name": format!("Link {n}"), "line": n / 2, "main": true })).chain([json!({ "n": 401, "kind": "field", "name": "Search", "value": "", "line": 299, "main": false })]).collect();
        let page = json!({ "title": "Mountain", "lines": lines, "things": things });
        let top = shorten(&page, "https://x.org/", "", 0, TEXT_MAX);
        assert!(top.len() <= TEXT_MAX && top.starts_with("Mountain\nhttps://x.org/\n\nParagraph 0 "), "{}", top.len());
        assert!(top.contains("[401] field Search") && top.contains("[1] link Link 1\n") && top.contains("more things not shown"));
        let from: usize = top.split("from=").nth(1).unwrap().split('.').next().unwrap().parse().unwrap();
        assert!(shorten(&page, "", "", from, TEXT_MAX).contains(&format!("Paragraph {from} ")));
        let found = shorten(&page, "", "Height", 0, TEXT_MAX);
        assert!(found.contains("5,895 m") && !found.contains("Paragraph 5 ") && found.len() <= TEXT_MAX);
        assert!(shorten(&page, "", "zebra", 0, TEXT_MAX).contains("not in the text"));
        assert!(shorten(&json!({ "lines": ["é".repeat(5000)] }), "", "", 0, SHORT_MAX).len() <= SHORT_MAX);
        assert!(shorten(&Value::Null, "", "", 99, SHORT_MAX).len() < 20);
    }
}
