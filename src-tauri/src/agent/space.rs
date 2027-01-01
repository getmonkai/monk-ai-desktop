// Where the programs of a job live (owner, 2027-01-01): a desktop of their own, so nothing shows up on the user's screen and
// the user's keyboard and mouse stay theirs. Windows ties a process to the desktop it was started on, so a second copy of
// Monk AI runs there without a window, does what apps.rs says, and answers over its input and output, one line each.
use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::mem::{size_of, zeroed};
use std::os::windows::io::FromRawHandle;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, LazyLock, Mutex, mpsc};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::System::JobObjects::*;
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::StationsAndDesktops::CreateDesktopW;
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};

use super::Did;
use super::apps::win;

type Res<T> = Result<T, String>;

pub const FLAG: &str = "--agent-space";
const NO: &str = "Monk AI could not make a place for programs to work in.";

// ---- On the hidden desktop

pub fn serve() {
    let (tx, rx) = mpsc::channel::<Value>();
    let stop = Arc::new(AtomicBool::new(false));
    let halt = stop.clone();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            match serde_json::from_str::<Value>(&line) {
                Ok(v) if v["op"] == "stop" => halt.store(true, SeqCst),
                Ok(v) => drop(tx.send(v)),
                Err(_) => {}
            }
        }
        // Monk AI is gone.
        std::process::exit(0);
    });
    for v in rx {
        stop.store(false, SeqCst);
        let (action, mut args) = (v["action"].as_str().unwrap_or("").to_string(), v["args"].clone());
        let halted = || stop.load(SeqCst);
        let out = match v["op"].as_str() {
            Some("facts") => win::facts(&action, &mut args).map(|app| json!({ "args": args, "app": app })),
            Some("close") => win::close_all().map(|left| json!(left)),
            _ => win::go(&action, &args, &halted).map(|d| json!({ "text": d.text, "outside": d.outside })),
        };
        let line = match out {
            Ok(x) => json!({ "id": v["id"], "ok": x }),
            Err(e) => json!({ "id": v["id"], "no": e }),
        };
        let mut o = std::io::stdout().lock();
        if writeln!(o, "{line}").and_then(|()| o.flush()).is_err() {
            return;
        }
    }
}

// ---- On the user's side

struct Helper {
    process: isize,
    to: File,
    from: mpsc::Receiver<Value>,
}
impl Drop for Helper {
    // The programs it opened stay: a new helper finds them again.
    fn drop(&mut self) {
        unsafe {
            TerminateProcess(self.process as HANDLE, 0);
            CloseHandle(self.process as HANDLE);
        }
    }
}
#[derive(Default)]
struct Space {
    // Everything started there is in this job, and ends with Monk AI: a program nobody can see must not stay behind.
    job: isize,
    desk: isize,
    helper: Option<Helper>,
    asked: u64,
    // Programs that came up on the user's screen anyway.
    shy: HashSet<String>,
}
static SPACE: LazyLock<Mutex<Space>> = LazyLock::new(Default::default);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

#[cfg(not(test))]
fn command() -> Res<String> {
    Ok(format!("\"{}\" {FLAG}", std::env::current_exe().map_err(|_| NO)?.display()))
}
#[cfg(test)]
fn command() -> Res<String> {
    Ok(format!("\"{}\" --ignored --exact agent::space::tests::the_helper_itself --nocapture", std::env::current_exe().map_err(|_| NO)?.display()))
}

impl Space {
    fn ready(&mut self) -> Res<&mut Helper> {
        unsafe {
            if self.job == 0 {
                let job = CreateJobObjectW(null(), null());
                let mut limit: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
                limit.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                if job.is_null() || SetInformationJobObject(job, JobObjectExtendedLimitInformation, (&raw const limit).cast(), size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32) == 0 {
                    return Err(NO.into());
                }
                self.job = job as isize;
            }
            if self.desk == 0 {
                // Kept open, or the desktop goes away between two helpers.
                let name = wide(&format!("MonkAI-{}", std::process::id()));
                self.desk = CreateDesktopW(name.as_ptr(), null(), null(), 0, 0x1000_0000, null()) as isize;
                if self.desk == 0 {
                    return Err(NO.into());
                }
            }
            if self.helper.is_none() {
                self.helper = Some(self.start()?);
            }
        }
        self.helper.as_mut().ok_or_else(|| NO.into())
    }

    unsafe fn start(&self) -> Res<Helper> {
        unsafe {
            let may = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: null_mut(), bInheritHandle: 1 };
            let (mut in_r, mut in_w, mut out_r, mut out_w): (HANDLE, HANDLE, HANDLE, HANDLE) = zeroed();
            if CreatePipe(&mut in_r, &mut in_w, &may, 0) == 0 {
                return Err(NO.into());
            }
            if CreatePipe(&mut out_r, &mut out_w, &may, 0) == 0 {
                CloseHandle(in_r);
                CloseHandle(in_w);
                return Err(NO.into());
            }
            SetHandleInformation(in_w, HANDLE_FLAG_INHERIT, 0);
            SetHandleInformation(out_r, HANDLE_FLAG_INHERIT, 0);
            let (to, from) = (File::from_raw_handle(in_w), File::from_raw_handle(out_r));
            let mut desk = wide(&format!("WinSta0\\MonkAI-{}", std::process::id()));
            let mut line = wide(&command()?);
            let mut si: STARTUPINFOW = zeroed();
            si.cb = size_of::<STARTUPINFOW>() as u32;
            si.lpDesktop = desk.as_mut_ptr();
            si.dwFlags = STARTF_USESTDHANDLES;
            (si.hStdInput, si.hStdOutput, si.hStdError) = (in_r, out_w, null_mut());
            let mut pi: PROCESS_INFORMATION = zeroed();
            let ok = CreateProcessW(null(), line.as_mut_ptr(), null(), null(), 1, CREATE_SUSPENDED | CREATE_NO_WINDOW, null(), null(), &si, &mut pi);
            CloseHandle(in_r);
            CloseHandle(out_w);
            if ok == 0 {
                return Err(NO.into());
            }
            let kept = AssignProcessToJobObject(self.job as HANDLE, pi.hProcess) != 0;
            if kept {
                ResumeThread(pi.hThread);
            } else {
                TerminateProcess(pi.hProcess, 0);
            }
            CloseHandle(pi.hThread);
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                for l in BufReader::new(from).lines().map_while(Result::ok) {
                    if let Some(v) = l.find('{').and_then(|i| serde_json::from_str::<Value>(&l[i..]).ok()) {
                        if tx.send(v).is_err() {
                            return;
                        }
                    }
                }
            });
            let h = Helper { process: pi.hProcess as isize, to, from: rx };
            if kept { Ok(h) } else { Err(NO.into()) }
        }
    }

    fn holds(&self, pid: u32) -> bool {
        unsafe {
            let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if p.is_null() {
                return false;
            }
            let mut yes = 0;
            let ok = self.job != 0 && IsProcessInJob(p, self.job as HANDLE, &mut yes) != 0;
            CloseHandle(p);
            ok && yes != 0
        }
    }

    // Started, but on the user's screen: gone at once. Only what this job started is ended; anything else is asked to close.
    fn clear(&self, old: &HashSet<isize>, exe: &str) -> bool {
        let mut any = false;
        for h in win::on_screen().into_iter().filter(|h| !old.contains(h)) {
            let Some((name, pid)) = win::program(h) else { continue };
            let ours = self.holds(pid);
            if !ours && (exe.is_empty() || !name.eq_ignore_ascii_case(exe)) {
                continue;
            }
            any = true;
            unsafe {
                PostMessageW(h as _, WM_CLOSE, 0, 0);
                if ours {
                    let p = OpenProcess(PROCESS_TERMINATE, 0, pid);
                    if !p.is_null() {
                        TerminateProcess(p, 0);
                        CloseHandle(p);
                    }
                }
            }
        }
        any
    }

    fn ask(&mut self, op: &str, action: &str, args: &Value, exe: &str, stop: &dyn Fn() -> bool) -> Res<Value> {
        let old: HashSet<isize> = win::on_screen().into_iter().collect();
        self.asked += 1;
        let id = self.asked;
        let line = format!("{}\n", json!({ "id": id, "op": op, "action": action, "args": args }));
        let sent = self.ready()?.to.write_all(line.as_bytes());
        if sent.is_err() {
            // It ended by itself since the last time.
            self.helper = None;
            self.ready()?.to.write_all(line.as_bytes()).map_err(|_| NO)?;
        }
        let mut end = Instant::now() + Duration::from_secs(50);
        let (mut told, mut shown) = (false, false);
        let out = loop {
            let got = match &self.helper {
                Some(h) => h.from.recv_timeout(Duration::from_millis(20)),
                None => break Err(NO.to_string()),
            };
            shown |= self.clear(&old, exe);
            match got {
                Ok(v) if v["id"] == id => break v["no"].as_str().map_or_else(|| Ok(v["ok"].clone()), |e| Err(e.into())),
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(_) => {
                    self.helper = None;
                    break Err("Monk AI lost that program. Look at the open windows again.".into());
                }
            }
            if !told && stop() {
                told = true;
                end = Instant::now() + Duration::from_secs(3);
                if let Some(h) = &mut self.helper {
                    let _ = h.to.write_all(b"{\"op\":\"stop\"}\n");
                }
            }
            if Instant::now() > end {
                self.helper = None;
                break Err(if told { "Stopped.".into() } else { "The program is not answering.".to_string() });
            }
        };
        if shown {
            if !exe.is_empty() {
                self.shy.insert(exe.to_lowercase());
            }
            return Err("That came up on your screen instead of in the background, so Monk AI closed it again. Do it another way.".into());
        }
        out
    }
}

fn space() -> std::sync::MutexGuard<'static, Space> {
    SPACE.lock().unwrap_or_else(|e| e.into_inner())
}

// A program that already runs for the user would show its new window there, or pull the job into the user's own.
fn free(s: &Space, name: &str, exe: &str) -> Res<()> {
    if s.shy.contains(&exe.to_lowercase()) {
        return Err(format!("{name} only opens on the screen of the user, so jobs do not use it."));
    }
    let all = sysinfo::System::new_with_specifics(sysinfo::RefreshKind::nothing().with_processes(sysinfo::ProcessRefreshKind::nothing()));
    let taken = all.processes().values().any(|p| p.name().to_string_lossy().eq_ignore_ascii_case(exe) && !s.holds(p.pid().as_u32()));
    if taken { Err(format!("The user has {name} open. Jobs only use it after the user closes it, so nothing gets in their way.")) } else { Ok(()) }
}

pub fn facts(action: &str, args: &mut Value) -> Res<Option<(String, String)>> {
    if action == "app.open" {
        let app = win::facts(action, args)?;
        if let Some((exe, name)) = &app {
            // Closed programs are the gate's to refuse, in its own words.
            if super::gate::closed_app(exe, name, &[]).is_none() {
                if args["file"].as_str().unwrap_or("").is_empty() {
                    return Err(format!("{name} can only open on the screen of the user, so jobs do not use it. Do it another way."));
                }
                free(&space(), name, exe)?;
            }
        }
        return Ok(app);
    }
    let v = space().ask("facts", action, args, "", &|| false)?;
    *args = v["args"].clone();
    Ok(serde_json::from_value(v["app"].clone()).unwrap_or(None))
}

pub fn go(action: &str, args: &Value, stop: &dyn Fn() -> bool) -> Res<Did> {
    let mut s = space();
    let exe = if action == "app.open" { args["program"].as_str().unwrap_or("") } else { "" };
    if action == "app.open" {
        free(&s, args["name"].as_str().unwrap_or("It"), exe)?;
    }
    let v = s.ask("go", action, args, exe, stop)?;
    Ok(Did { text: v["text"].as_str().unwrap_or("").into(), outside: v["outside"] == true, ..Default::default() })
}

// A job is over. Each window is asked to close; the names of those that stay, such as for a question about saving.
pub fn close() -> Vec<String> {
    let mut s = space();
    if s.helper.is_none() {
        return vec![];
    }
    s.ask("close", "", &Value::Null, "", &|| false).ok().and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default()
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    // Not a test: what command() starts while testing.
    #[test]
    #[ignore]
    fn the_helper_itself() {
        if std::env::args().any(|a| a == "--exact") {
            serve();
        }
    }

    // ---- Real programs on the hidden desktop. cargo test agent::space -- --ignored --test-threads=1 --nocapture

    const GO: &dyn Fn() -> bool = &|| false;

    // Counts what the user would notice: new windows on their screen, and a window in front that belongs to what runs here.
    struct Watch(Arc<AtomicBool>, std::thread::JoinHandle<(Vec<String>, Vec<String>, usize)>);
    impl Watch {
        fn new() -> Watch {
            let end = Arc::new(AtomicBool::new(false));
            let e = end.clone();
            let old: HashSet<isize> = win::on_screen().into_iter().collect();
            Watch(end, std::thread::spawn(move || {
                let (mut new, mut front, mut looks) = (HashSet::new(), vec![], 0);
                let mut was = unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow() } as isize;
                while !e.load(SeqCst) {
                    for h in win::on_screen().into_iter().filter(|h| !old.contains(h)) {
                        new.insert(win::program(h).map_or("?".into(), |p| p.0));
                    }
                    let f = unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow() } as isize;
                    if f != was {
                        front.push(win::program(f).map_or("none".into(), |p| p.0));
                        was = f;
                    }
                    looks += 1;
                    std::thread::sleep(Duration::from_millis(3));
                }
                (new.into_iter().collect(), front, looks)
            }))
        }
        fn end(self, what: &str) {
            self.0.store(true, SeqCst);
            let (new, front, looks) = self.1.join().unwrap();
            println!("   {what}: new windows on the user's screen {new:?}, front changes {front:?}, {looks} looks");
            assert!(new.is_empty() && front.is_empty(), "{what}");
        }
    }
    fn act(action: &str, mut args: Value) -> Res<String> {
        if let Some((exe, _)) = facts(action, &mut args)? {
            args["program"] = json!(exe.to_lowercase());
        }
        go(action, &args, GO).map(|d| d.text)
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
    fn programs_work_unseen() {
        if std::env::args().any(|a| a == "--exact") && std::env::args().any(|a| a.ends_with("the_helper_itself")) {
            return;
        }
        for round in 1..=2 {
            let w = Watch::new();
            let map = opened("Character Map");
            let seen = act("app.look", json!({ "window": map })).unwrap();
            let n = nth(&seen, "field \"Characters to copy");
            assert!(act("app.type", json!({ "window": map, "n": n, "text": "abc" })).unwrap().contains("reads \"abc\""));
            assert!(act("app.type", json!({ "window": map, "n": n, "text": "def", "add": true })).unwrap().contains("abcdef"));
            let view = nth(&seen, "\"Advanced view\"");
            // Left as it was: the program remembers this box.
            let small = seen.contains("\"Advanced view\" (off)");
            if !small {
                act("app.press", json!({ "window": map, "n": view })).unwrap();
            }
            let pic: Value = serde_json::from_str(&act("app.picture", json!({ "window": map })).unwrap()).unwrap();
            // A click at the end of the text, then a key there; then a click on a box.
            act("app.click", json!({ "window": map, "x": 440, "y": 512 })).unwrap();
            let t = act("app.key", json!({ "window": map, "key": "backspace" })).unwrap();
            assert!(t.contains("= \"abcde\""), "{t}");
            let t = act("app.click", json!({ "window": map, "x": 37, "y": 574 })).unwrap();
            assert!(t.contains("\"Advanced view\" (on)"), "{t}");
            act("app.press", json!({ "window": map, "n": view })).unwrap();
            println!("picture {}x{}", pic["width"], pic["height"]);
            let _ = std::fs::remove_file(pic["file"].as_str().unwrap());
            println!("closed, left open: {:?}", close());
            w.end(&format!("Character Map {round}"));
            let w = Watch::new();
            let paint = opened("Paint");
            let seen = act("app.look", json!({ "window": paint, "find": "pencil" })).unwrap();
            println!("{}", act("app.press", json!({ "window": paint, "n": nth(&seen, "encil") })).unwrap().lines().next().unwrap());
            println!("closed, left open: {:?}", close());
            w.end(&format!("Paint {round}"));
        }
    }

    #[test]
    #[ignore]
    fn programs_that_would_show_are_refused() {
        let w = Watch::new();
        for name in ["Calculator", "Camera"] {
            let e = act("app.open", json!({ "app": name })).unwrap_err();
            println!("{name}: {e}");
            assert!(e.contains("screen"));
        }
        w.end("refused programs");
        // Already running for the user: here a copy without a window.
        use std::os::windows::process::CommandExt;
        let mut mine = std::process::Command::new("ping.exe").args(["-n", "20", "127.0.0.1"]).creation_flags(0x0800_0000).stdout(std::process::Stdio::null()).spawn().unwrap();
        assert!(free(&space(), "Ping", "PING.EXE").unwrap_err().contains("has Ping open"));
        let _ = mine.kill();
        assert!(free(&space(), "Ping", "no-such-program.exe").is_ok());
    }
}
