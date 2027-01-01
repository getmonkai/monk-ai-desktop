// Where the programs of a job live on Linux (owner, 2027-01-01): an X server of their own (Xvfb) that no screen shows, with
// their own session bus and accessibility bus, so nothing shows up on the user's screen and the user's keyboard, mouse and
// clipboard stay theirs. As on Windows (space.rs), a second copy of Monk AI works in there and answers over its input and
// output, one line each. It owns the X server and everything started on it, and ends all of it when its input ends, which
// also happens when Monk AI is killed. The words the model reads are the same as on Windows (apps.rs).
//
// This keeps normal programs off the user's screen. It is not a sandbox: a program that goes looking for the user's display
// on purpose can still reach it, as any program of the same user can.
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{SocketAddr, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use x11rb::connection::Connection as _;
use x11rb::protocol::res::{self, ConnectionExt as _};
use x11rb::protocol::xproto::*;
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::{DefaultStream, RustConnection};
use x11rb::wrapper::ConnectionExt as _;
use zbus::blocking::Connection as Bus;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

use super::apps::common::*;
use super::{Did, gate};

pub const FLAG: &str = "--agent-space";
const NO: &str = "Monk AI could not make a place for programs to work in.";
const NO_READ: &str = "Monk AI could not read that window.";
const NOT_OPEN: &str = "That window is not open. Use apps.list.";
const CHANGED: &str = "The window changed since it was looked at. Look again.";
const SECRET: &str = "Password boxes are closed to jobs.";
const SCREEN: (u16, u16) = (1280, 800);
// A window with more than this is cut off: every part is several calls.
const NODES: usize = 3000;

// Variables that would lead a program to the user's own screen, keyboard or session.
const USERS_OWN: [&str; 14] = [
    "DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "XAUTHORITY", "DBUS_SESSION_BUS_ADDRESS", "DBUS_STARTER_ADDRESS", "DBUS_STARTER_BUS_TYPE",
    "AT_SPI_BUS_ADDRESS", "SESSION_MANAGER", "DESKTOP_STARTUP_ID", "XDG_ACTIVATION_TOKEN", "NO_AT_BRIDGE", "HYPRLAND_INSTANCE_SIGNATURE", "SWAYSOCK",
];
// Set for everything on the private display, and never taken from a program's shortcut.
const FIXED: [(&str, &str); 11] = [
    ("XDG_SESSION_TYPE", "x11"), ("GDK_BACKEND", "x11"), ("QT_QPA_PLATFORM", "xcb"), ("QT_ACCESSIBILITY", "1"), ("QT_LINUX_ACCESSIBILITY_ALWAYS_ON", "1"), ("MOZ_ENABLE_WAYLAND", "0"), ("GVFS_DISABLE_FUSE", "1"), ("GTK_USE_PORTAL", "0"),
    // No system bus: asking it for an administrator would put the password question on the user's screen.
    ("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/nonexistent"),
    // Waiting for a desktop that is not there makes GTK programs slow to start.
    ("ADW_DISABLE_PORTAL", "1"), ("GDK_DEBUG", "no-portals"),
];

// ---- Which program a process is

// Names under which a program is started, and the name its process has.
fn alias(name: &str) -> String {
    let n = name.to_lowercase();
    match n.as_str() {
        "google-chrome" | "google-chrome-stable" | "google-chrome-beta" => "chrome",
        "chromium-browser" => "chromium",
        "firefox-esr" | "firefox-bin" => "firefox",
        "microsoft-edge" | "microsoft-edge-stable" => "msedge",
        "brave-browser" | "brave-browser-stable" => "brave",
        "vivaldi-bin" | "vivaldi-stable" => "vivaldi",
        "libreoffice" | "soffice" | "localc" | "lowriter" | "loimpress" | "lodraw" | "lobase" | "lomath" => "soffice.bin",
        _ => return n,
    }
    .into()
}

fn interpreter(name: &str) -> bool {
    ["python", "perl", "ruby", "gjs", "node", "java", "mono"].iter().any(|i| name.strip_prefix(i).is_some_and(|rest| rest.chars().all(|c| c.is_ascii_digit() || c == '.' || c == '-') || rest == "-console"))
}

fn file_name(path: &str) -> String {
    path.rsplit('/').next().unwrap_or("").to_string()
}

// From the program file and the arguments: a script counts as itself, not as what runs it.
fn program_name(exe: &str, argv: &[String]) -> String {
    let exe = file_name(exe.trim_end_matches(" (deleted)"));
    if interpreter(&exe) {
        if let Some(script) = argv.iter().skip(1).find(|a| !a.starts_with('-')) {
            return alias(&file_name(script));
        }
    }
    alias(&exe)
}

// None: a process that is gone, or not the user's to look into.
fn program(pid: u32) -> Option<String> {
    let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    let argv: Vec<String> = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default().split(|&b| b == 0).filter(|a| !a.is_empty()).map(|a| String::from_utf8_lossy(a).into_owned()).collect();
    Some(program_name(&exe.to_string_lossy(), &argv))
}

fn processes() -> impl Iterator<Item = u32> {
    std::fs::read_dir("/proc").into_iter().flatten().flatten().filter_map(|e| e.file_name().to_str()?.parse().ok())
}
fn parent(pid: u32) -> Option<u32> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    s.rsplit_once(')')?.1.split_whitespace().nth(1)?.parse().ok()
}
fn below(mut pid: u32, root: u32) -> bool {
    for _ in 0..64 {
        match parent(pid) {
            Some(p) if p == root => return true,
            Some(p) if p > 1 => pid = p,
            _ => return false,
        }
    }
    false
}
fn my_uid() -> u32 {
    unsafe { libc::getuid() }
}

// A program that already runs for the user could hand the job over to the user's window, or lock it out. ours: the helper,
// whose descendants are the job's own.
fn free(ours: Option<u32>, name: &str, exe: &str) -> Res<()> {
    let exe = alias(exe);
    let taken = processes().any(|pid| std::fs::metadata(format!("/proc/{pid}")).is_ok_and(|m| m.uid() == my_uid()) && program(pid).as_deref() == Some(exe.as_str()) && !ours.is_some_and(|o| below(pid, o)));
    if taken { Err(format!("The user has {name} open. Jobs only use it after the user closes it, so nothing gets in their way.")) } else { Ok(()) }
}

// ---- Installed programs (.desktop files)

#[derive(Default)]
struct Shortcut {
    name: String,
    exec: String,
    try_exec: String,
}

// Strings in a .desktop file have their own escapes, before anything else is read from them.
fn unescape(s: &str) -> String {
    let mut out = String::new();
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') | None => out.push('\\'),
            Some(x) => {
                out.push('\\');
                out.push(x);
            }
        }
    }
    out
}

// None: nothing a job should be offered.
fn entry(text: &str) -> Option<Shortcut> {
    let mut e = Shortcut::default();
    let (mut inside, mut app) = (false, false);
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            inside = line == "[Desktop Entry]";
            continue;
        }
        let Some((k, v)) = line.split_once('=').filter(|_| inside) else { continue };
        let (k, v) = (k.trim(), v.trim_start());
        match k {
            "Type" => app = v == "Application",
            "Name" => e.name = unescape(v),
            "Exec" => e.exec = unescape(v),
            "TryExec" => e.try_exec = unescape(v),
            "NoDisplay" | "Hidden" | "Terminal" if v == "true" => return None,
            _ => {}
        }
    }
    (app && !e.name.trim().is_empty() && !e.exec.is_empty()).then_some(e)
}

// The Exec line as a list of arguments, by the Desktop Entry Specification. No shell ever sees it.
fn arguments(exec: &str, name: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut it = exec.chars().peekable();
    loop {
        while it.next_if(|c| c.is_whitespace()).is_some() {}
        if it.peek().is_none() {
            return (!out.is_empty()).then_some(out);
        }
        let (mut arg, mut quoted, mut ever_quoted) = (String::new(), false, false);
        while let Some(c) = it.next_if(|c| quoted || !c.is_whitespace()) {
            match c {
                '"' => {
                    quoted = !quoted;
                    ever_quoted = true;
                }
                '\\' if quoted => arg.push(it.next()?),
                // Files and web addresses to open are never given; %i and the old codes add nothing either.
                '%' => match it.next()? {
                    '%' => arg.push('%'),
                    'c' => arg.push_str(name),
                    _ => {}
                },
                c => arg.push(c),
            }
        }
        if quoted {
            return None;
        }
        if ever_quoted || !arg.is_empty() {
            out.push(arg);
        }
    }
}

#[derive(Debug, PartialEq)]
struct Start {
    argv: Vec<String>,
    env: Vec<(String, String)>,
    // What the gate is asked about. More than one name when the program goes by several.
    names: Vec<String>,
}

fn assignment(s: &str) -> Option<(&str, &str)> {
    s.split_once('=').filter(|(k, _)| !k.is_empty() && !k.starts_with('-') && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
}

// What really starts. None: a wrapper that hides which program it is, or one that cannot be kept off the user's screen, so
// jobs do not use it.
fn unwrap(mut argv: Vec<String>) -> Option<Start> {
    let mut env = Vec::new();
    let mut head = file_name(argv.first()?);
    if head == "env" {
        argv.remove(0);
        while let Some((k, v)) = argv.first().and_then(|a| assignment(a)) {
            if !USERS_OWN.contains(&k) && !FIXED.iter().any(|f| f.0 == k) && k != "XDG_RUNTIME_DIR" {
                env.push((k.to_string(), v.to_string()));
            }
            argv.remove(0);
        }
        head = file_name(argv.first()?);
        if head.starts_with('-') || head == "env" {
            return None;
        }
    }
    let names = match head.as_str() {
        // Snap gives a program the user's own runtime folder again, and with it the way to the user's screen.
        // shortcut: no snaps (Ubuntu's Firefox is one). Allow them once one is proven to stay on the private display.
        "snap" | "sh" | "bash" | "dash" | "zsh" | "fish" | "pkexec" | "sudo" | "gksu" | "gksudo" | "su" | "systemd-run" | "nohup" | "nice" | "setsid" | "xdg-open" | "gio" | "gtk-launch" | "dbus-run-session" | "dbus-launch" | "wine" | "xargs" | "timeout" | "stdbuf" => return None,
        "flatpak" => {
            let run = argv.iter().position(|a| a == "run")?;
            let command = argv[run + 1..].iter().find_map(|a| a.strip_prefix("--command=")).map(file_name);
            let id = argv[run + 1..].iter().find(|a| !a.starts_with('-') && !a.starts_with('@'))?;
            let short = id.rsplit('.').next()?.to_string();
            std::iter::once(command.unwrap_or_else(|| short.clone())).chain([short]).collect()
        }
        h if interpreter(h) => {
            let script = argv.get(1).filter(|a| !a.starts_with('-'))?;
            vec![file_name(script)]
        }
        _ => vec![head.clone()],
    };
    let names = names.iter().map(|n| alias(n)).collect();
    Some(Start { argv, env, names })
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let runs = |p: &Path| std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    if name.contains('/') {
        return Some(PathBuf::from(name)).filter(|p| p.is_absolute() && runs(p));
    }
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).filter(|d| d.is_absolute()).map(|d| d.join(name)).find(|p| runs(p))
}

// A snap, or a small script that starts one (as Ubuntu does for Firefox).
fn is_snap(path: &Path) -> bool {
    if path.starts_with("/snap") || std::fs::canonicalize(path).is_ok_and(|p| p.file_name().is_some_and(|f| f == "snap")) {
        return true;
    }
    let mut head = [0u8; 4096];
    let n = std::fs::File::open(path).and_then(|mut f| f.read(&mut head)).unwrap_or(0);
    head.starts_with(b"#!") && String::from_utf8_lossy(&head[..n]).contains("/snap/bin/")
}

// One entry as apps.rs knows programs. file: empty when jobs cannot start it; line: the arguments and variables.
fn app_of(e: Shortcut) -> Option<App> {
    if !e.try_exec.is_empty() && find_in_path(&e.try_exec).is_none() {
        return None;
    }
    let argv = arguments(&e.exec, &e.name)?;
    let first = file_name(&argv[0]);
    let refused = |name: String| Some(App { exe: alias(&first), name, file: String::new(), line: String::new() });
    let Some(mut start) = unwrap(argv) else { return refused(e.name) };
    let path = find_in_path(&start.argv[0])?;
    if is_snap(&path) {
        return refused(e.name);
    }
    // A link under another name (x-terminal-emulator and the like) counts under both. Snap's links all point to snap itself.
    if let Some(real) = std::fs::canonicalize(&path).ok().map(|p| alias(&file_name(&p.to_string_lossy()))).filter(|r| !interpreter(r)) {
        start.names.push(real);
    }
    start.argv[0] = path.to_string_lossy().into_owned();
    // If any of the names is closed, that is the one the gate hears.
    let exe = start.names.iter().find(|n| gate::closed_app(n, &e.name, &[]).is_some()).or(start.names.first())?.clone();
    Some(App { exe, name: e.name, file: start.argv[0].clone(), line: json!([start.argv, start.env]).to_string() })
}

fn app_folders() -> Vec<PathBuf> {
    let home = dirs::home_dir().unwrap_or_default();
    let own = std::env::var("XDG_DATA_HOME").ok().filter(|d| !d.is_empty()).map(PathBuf::from).unwrap_or_else(|| home.join(".local/share"));
    let system = std::env::var("XDG_DATA_DIRS").ok().filter(|d| !d.is_empty()).unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    let mut all = vec![own.clone()];
    all.extend(std::env::split_paths(&system));
    all.extend([own.join("flatpak/exports/share"), "/var/lib/flatpak/exports/share".into()]);
    let mut all: Vec<PathBuf> = all.into_iter().map(|d| d.join("applications")).collect();
    all.push("/var/lib/snapd/desktop/applications".into());
    all
}

// The first folder with a file name wins, also when that file hides the program.
fn installed_in(folders: &[PathBuf]) -> Vec<App> {
    let mut seen = std::collections::HashSet::new();
    let mut apps: Vec<App> = Vec::new();
    for root in folders {
        let mut open = vec![root.clone()];
        let mut found = Vec::new();
        while let Some(dir) = open.pop() {
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = e.path();
                if path.is_dir() && open.len() < 100 {
                    open.push(path);
                } else if path.extension().is_some_and(|x| x == "desktop") {
                    found.push(path);
                }
            }
        }
        found.sort();
        for path in found {
            let id = path.strip_prefix(root).unwrap_or(&path).to_string_lossy().replace('/', "-");
            if !seen.insert(id) {
                continue;
            }
            let Some(app) = std::fs::read_to_string(&path).ok().and_then(|t| entry(&t)).and_then(app_of) else { continue };
            if !apps.iter().any(|a| a.name.eq_ignore_ascii_case(&app.name)) {
                apps.push(app);
            }
        }
    }
    apps
}

// ---- On the user's side

struct Helper {
    child: Child,
    to: Option<ChildStdin>,
    from: mpsc::Receiver<Value>,
}
impl Drop for Helper {
    // Its input ends, and it takes everything with it.
    fn drop(&mut self) {
        self.to = None;
        let end = Instant::now() + Duration::from_secs(3);
        while matches!(self.child.try_wait(), Ok(None)) {
            if Instant::now() > end {
                let _ = self.child.kill();
                let _ = self.child.wait();
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
#[derive(Default)]
struct Host {
    helper: Option<Helper>,
    asked: u64,
}
static HOST: LazyLock<Mutex<Host>> = LazyLock::new(Default::default);

fn command() -> Res<Command> {
    // The running file itself, even when an update has replaced it since.
    let mut c = Command::new("/proc/self/exe");
    if cfg!(test) {
        c.args(["--ignored", "--exact", "agent::linux::tests::the_helper_itself", "--nocapture"]);
    } else {
        c.arg(FLAG);
    }
    Ok(c)
}

impl Host {
    fn ready(&mut self) -> Res<&mut Helper> {
        if self.helper.as_mut().is_some_and(|h| !matches!(h.child.try_wait(), Ok(None))) {
            self.helper = None;
        }
        if self.helper.is_none() {
            let mut c = command()?;
            // The helper never even learns where the user's screen is.
            for k in USERS_OWN {
                c.env_remove(k);
            }
            // A group of its own: a signal to Monk AI's group must not end it before it has cleaned up.
            c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(if cfg!(test) { Stdio::inherit() } else { Stdio::null() }).process_group(0);
            let mut child = c.spawn().map_err(|_| NO)?;
            let (to, from) = (child.stdin.take(), child.stdout.take().ok_or(NO)?);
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
            self.helper = Some(Helper { child, to, from: rx });
        }
        self.helper.as_mut().ok_or_else(|| NO.into())
    }

    fn send(&mut self, line: &str) -> Res<()> {
        let h = self.ready()?;
        h.to.as_mut().ok_or(NO)?.write_all(line.as_bytes()).map_err(|_| NO.into())
    }

    fn ask(&mut self, op: &str, action: &str, args: &Value, stop: &dyn Fn() -> bool) -> Res<Value> {
        self.asked += 1;
        let id = self.asked;
        let line = format!("{}\n", json!({ "id": id, "op": op, "action": action, "args": args }));
        if self.send(&line).is_err() {
            // It ended by itself since the last time.
            self.helper = None;
            self.send(&line)?;
        }
        let mut end = Instant::now() + Duration::from_secs(50);
        let mut told = false;
        loop {
            let got = match &self.helper {
                Some(h) => h.from.recv_timeout(Duration::from_millis(20)),
                None => return Err(NO.into()),
            };
            match got {
                Ok(v) if v["id"] == id => return v["no"].as_str().map_or_else(|| Ok(v["ok"].clone()), |e| Err(e.into())),
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(_) => {
                    self.helper = None;
                    return Err("Monk AI lost that program. Look at the open windows again.".into());
                }
            }
            if !told && stop() {
                told = true;
                end = Instant::now() + Duration::from_secs(3);
                let _ = self.send("{\"op\":\"stop\"}\n");
            }
            if Instant::now() > end {
                self.helper = None;
                return Err(if told { "Stopped.".into() } else { "The program is not answering.".to_string() });
            }
        }
    }

    fn pid(&self) -> Option<u32> {
        self.helper.as_ref().map(|h| h.child.id())
    }
}

fn host() -> std::sync::MutexGuard<'static, Host> {
    HOST.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn facts(action: &str, args: &mut Value) -> Res<Option<(String, String)>> {
    if action == "app.open" {
        let apps = installed_in(&app_folders());
        let app = resolve(args["app"].as_str().unwrap_or(""), &apps)?;
        args["name"] = json!(app.name);
        args["file"] = json!(app.file);
        args["line"] = json!(app.line);
        // Closed programs are the gate's to refuse, in its own words.
        if gate::closed_app(&app.exe, &app.name, &[]).is_none() {
            if app.file.is_empty() {
                return Err(format!("{} starts in a way Monk AI cannot keep in the background, so jobs do not use it.", app.name));
            }
            free(host().pid(), &app.name, &app.exe)?;
        }
        return Ok(Some((app.exe.clone(), app.name.clone())));
    }
    let v = host().ask("facts", action, args, &|| false)?;
    *args = v["args"].clone();
    Ok(serde_json::from_value(v["app"].clone()).unwrap_or(None))
}

pub fn go(action: &str, args: &Value, stop: &dyn Fn() -> bool) -> Res<Did> {
    let mut h = host();
    if action == "app.open" {
        free(h.pid(), args["name"].as_str().unwrap_or("It"), args["program"].as_str().unwrap_or(""))?;
    }
    let v = h.ask("go", action, args, stop)?;
    Ok(Did { text: v["text"].as_str().unwrap_or("").into(), outside: v["outside"] == true, ..Default::default() })
}

// A job is over. Each window is asked to close; the names of those that stay, such as for a question about saving.
pub fn close() -> Vec<String> {
    let mut h = host();
    if h.helper.is_none() {
        return vec![];
    }
    h.ask("close", "", &Value::Null, &|| false).ok().and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default()
}

// ---- In the helper: the private display

struct Desk {
    x: RustConnection,
    root: u32,
    // The accessibility bus.
    a11y: Bus,
    // Held open, or org.a11y.Bus forgets that a screen reader is here.
    _session: Bus,
    // What every program started here gets.
    env: Vec<(String, String)>,
    atoms: HashMap<&'static str, u32>,
}
static DESK: OnceLock<Desk> = OnceLock::new();
// What to remove when the helper ends.
static DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

fn missing(what: &str, package: &str) -> String {
    format!("Monk AI needs {what} to use programs unseen. Install the package {package} and try again.")
}

// A list like PATH without what points into the AppImage. None: nothing is left.
fn without(image: &str, value: &str) -> Option<String> {
    let kept: Vec<&str> = value.split(':').filter(|p| !p.starts_with(image)).collect();
    Some(kept.join(":")).filter(|k| !k.is_empty())
}

// From an AppImage, Monk AI's own libraries must not reach other programs.
fn outside_appimage(c: &mut Command) {
    let Some(image) = std::env::var("APPDIR").ok().filter(|i| !i.is_empty()) else { return };
    for (k, v) in std::env::vars().filter(|(_, v)| v.contains(&image)) {
        match without(&image, &v) {
            Some(kept) => c.env(k, kept),
            None => c.env_remove(k),
        };
    }
}

// A child that ends when the helper does, however it ends. Only for the main thread, which lives as long as the helper.
fn tied(c: &mut Command) -> &mut Command {
    unsafe {
        c.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            Ok(())
        })
    }
}

// The first line a program writes, or None after a while.
fn first_line(from: impl Read + Send + 'static) -> Option<String> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut from = BufReader::new(from);
        let mut line = String::new();
        let _ = from.read_line(&mut line);
        let _ = tx.send(line);
        // Read on, or the writer stops when the pipe is full.
        let _ = std::io::copy(&mut from, &mut std::io::sink());
    });
    rx.recv_timeout(Duration::from_secs(15)).ok().map(|l| l.trim().to_string()).filter(|l| !l.is_empty())
}

fn peer(s: &UnixStream) -> Option<u32> {
    let mut who: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let ok = unsafe { libc::getsockopt(s.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut who).cast(), &mut len) };
    (ok == 0).then_some(who.pid as u32)
}

// Only the X server started here: the process at the other end is asked about, so no other display can pass for it.
fn connect(number: u32, server: u32, cookie: &[u8]) -> Option<RustConnection> {
    let path = format!("/tmp/.X11-unix/X{number}");
    // Linux's abstract socket first: /tmp/.X11-unix can be read only (WSL).
    let stream = SocketAddr::from_abstract_name(&path).ok().and_then(|a| UnixStream::connect_addr(&a).ok()).or_else(|| UnixStream::connect(&path).ok())?;
    if peer(&stream) != Some(server) {
        return None;
    }
    let (stream, _) = DefaultStream::from_unix_stream(stream).ok()?;
    RustConnection::connect_to_stream_with_auth_info(stream, 0, b"MIT-MAGIC-COOKIE-1".to_vec(), cookie.to_vec()).ok()
}

// One entry of an Xauthority file that fits any display number.
fn authority(cookie: &[u8]) -> Vec<u8> {
    let mut out = vec![0xff, 0xff, 0, 0, 0, 0];
    for part in [b"MIT-MAGIC-COOKIE-1".as_slice(), cookie] {
        out.extend((part.len() as u16).to_be_bytes());
        out.extend(part);
    }
    out
}

// An X server that says its display number once it is ready.
fn xvfb() -> Command {
    let mut c = Command::new("Xvfb");
    let sockets = Path::new("/tmp/.X11-unix");
    // WSL mounts the folder of X sockets read only. Then only Linux's abstract socket is left, and the number must be one
    // that has no file there, or programs would find that other server instead.
    if sockets.is_dir() && unsafe { libc::access(c"/tmp/.X11-unix".as_ptr(), libc::W_OK) } != 0 {
        c.arg(format!(":{}", 1000 + rand::random::<u16>() % 20000)).args(["-nolisten", "unix"]);
    }
    c.args(["-displayfd", "1", "-nolisten", "tcp", "-noreset"]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    c
}

// The private session bus offers the accessibility service and nothing else. With the usual services, a program could wake
// the keyring, change the user's settings, or mount file systems into the private folder that then cannot be removed.
fn bus_config(dir: &Path) -> Res<PathBuf> {
    let services = dir.join("services");
    std::fs::create_dir(&services).map_err(|_| NO)?;
    std::fs::copy("/usr/share/dbus-1/services/org.a11y.Bus.service", services.join("org.a11y.Bus.service")).map_err(|_| missing("the accessibility service", "at-spi2-core"))?;
    let at = |p: &Path| p.to_string_lossy().replace('&', "&amp;").replace('<', "&lt;");
    let config = format!(
        "<busconfig><type>session</type><listen>unix:path={}</listen><servicedir>{}</servicedir><auth>EXTERNAL</auth>\
         <policy context=\"default\"><allow send_destination=\"*\" eavesdrop=\"true\"/><allow eavesdrop=\"true\"/><allow own=\"*\"/></policy></busconfig>",
        at(&dir.join("bus")),
        at(&services)
    );
    let file = dir.join("bus.conf");
    std::fs::write(&file, config).map_err(|_| NO)?;
    Ok(file)
}

fn start_desk() -> Res<Desk> {
    let base = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|d| d.is_dir()).unwrap_or_else(std::env::temp_dir);
    let dir = base.join(format!("monk-agent-{:016x}", rand::random::<u64>()));
    std::fs::DirBuilder::new().mode(0o700).create(&dir).map_err(|_| NO)?;
    *DIR.lock().unwrap_or_else(|e| e.into_inner()) = Some(dir.clone());
    let cookie: [u8; 16] = rand::random();
    let auth = dir.join("Xauthority");
    std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&auth).and_then(|mut f| f.write_all(&authority(&cookie))).map_err(|_| NO)?;

    let mut server = xvfb();
    outside_appimage(&mut server);
    server.args(["-screen", "0", &format!("{}x{}x24", SCREEN.0, SCREEN.1), "-auth"]).arg(&auth);
    let mut server = tied(&mut server).spawn().map_err(|_| missing("Xvfb", "xvfb (Fedora: xorg-x11-server-Xvfb)"))?;
    let number: u32 = first_line(server.stdout.take().ok_or(NO)?).and_then(|l| l.parse().ok()).ok_or(NO)?;
    let x = connect(number, server.id(), &cookie).ok_or(NO)?;

    let text = |p: &Path| p.to_string_lossy().into_owned();
    let mut env: Vec<(String, String)> = vec![("DISPLAY".into(), format!(":{number}")), ("XAUTHORITY".into(), text(&auth)), ("XDG_RUNTIME_DIR".into(), text(&dir))];
    env.extend(FIXED.iter().map(|(k, v)| (k.to_string(), v.to_string())));

    let mut bus = Command::new("dbus-daemon");
    outside_appimage(&mut bus);
    bus.args(["--nofork", "--nopidfile", "--print-address=1"]).arg(format!("--config-file={}", text(&bus_config(&dir)?))).envs(env.iter().cloned()).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    let mut bus = tied(&mut bus).spawn().map_err(|_| missing("D-Bus", "dbus (Fedora: dbus-daemon)"))?;
    let address = first_line(bus.stdout.take().ok_or(NO)?).ok_or(NO)?;
    env.push(("DBUS_SESSION_BUS_ADDRESS".into(), address.clone()));

    let reader = || missing("the accessibility service", "at-spi2-core");
    let open = |address: &str| zbus::blocking::connection::Builder::address(address).and_then(|b| b.method_timeout(Duration::from_secs(3)).build());
    let session = open(&address).map_err(|_| NO)?;
    let at: String = session.call_method(Some("org.a11y.Bus"), "/org/a11y/bus", Some("org.a11y.Bus"), "GetAddress", &()).and_then(|m| m.body().deserialize()).map_err(|_| reader())?;
    // Some programs only offer their contents when a screen reader is said to be there.
    for on in ["IsEnabled", "ScreenReaderEnabled"] {
        let _ = session.call_method(Some("org.a11y.Bus"), "/org/a11y/bus", Some("org.freedesktop.DBus.Properties"), "Set", &("org.a11y.Status", on, zbus::zvariant::Value::from(true)));
    }
    let a11y = open(&at).map_err(|_| reader())?;

    let root = x.setup().roots.first().ok_or(NO)?.root;
    let mut atoms = HashMap::new();
    for name in ["_NET_WM_NAME", "UTF8_STRING", "WM_PROTOCOLS", "WM_DELETE_WINDOW", "_NET_WM_WINDOW_TYPE", "_NET_WM_WINDOW_TYPE_DIALOG"] {
        atoms.insert(name, x.intern_atom(false, name.as_bytes()).ok().and_then(|c| c.reply().ok()).ok_or(NO)?.atom);
    }
    x.res_query_version(1, 2).ok().and_then(|c| c.reply().ok()).ok_or(NO)?;
    Ok(Desk { x, root, a11y, _session: session, env, atoms })
}

// Only from the main thread (see tied).
fn desk() -> Res<&'static Desk> {
    if let Some(d) = DESK.get() {
        return Ok(d);
    }
    match start_desk() {
        Ok(d) => Ok(DESK.get_or_init(|| d)),
        Err(e) => {
            // What did start is not left half alive.
            clean();
            Err(e)
        }
    }
}

// Everything started here, then the private folder. The helper is the parent of every orphan below it (subreaper), so
// nothing gets away by detaching itself.
fn clean() {
    let me = std::process::id();
    for _ in 0..100 {
        let left: Vec<u32> = processes().filter(|&p| below(p, me) && std::fs::read_to_string(format!("/proc/{p}/stat")).is_ok_and(|s| !s.contains(") Z "))).collect();
        if left.is_empty() {
            break;
        }
        for pid in left {
            unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if let Some(dir) = DIR.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = std::fs::remove_dir_all(dir);
    }
}

pub fn serve() {
    unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) };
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
        clean();
        std::process::exit(0);
    });
    loop {
        let v = match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(v) => v,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // Programs that ended are taken off the list of processes.
                while unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) } > 0 {}
                continue;
            }
            Err(_) => break,
        };
        stop.store(false, SeqCst);
        let (action, mut args) = (v["action"].as_str().unwrap_or("").to_string(), v["args"].clone());
        let halted = || stop.load(SeqCst);
        // A private display that died takes its programs with it: end here, and the next call starts afresh.
        if DESK.get().is_some_and(|d| d.x.get_input_focus().ok().and_then(|c| c.reply().ok()).is_none()) {
            break;
        }
        let out = desk().and_then(|d| match v["op"].as_str() {
            Some("facts") => {
                let mut a = args.clone();
                run(&|| false, 40, move |c| {
                    let app = d.facts(c, &action, &mut a)?;
                    Ok(json!({ "args": a, "app": app }))
                })
            }
            Some("close") => d.close_all().map(|left| json!(left)),
            _ => {
                let a = std::mem::take(&mut args);
                run(&halted, 40, move |c| d.go(c, &action, &a).map(|d| json!({ "text": d.text, "outside": d.outside })))
            }
        });
        let line = match out {
            Ok(x) => json!({ "id": v["id"], "ok": x }),
            Err(e) => json!({ "id": v["id"], "no": e }),
        };
        let mut o = std::io::stdout().lock();
        if writeln!(o, "{line}").and_then(|()| o.flush()).is_err() {
            break;
        }
    }
    clean();
}

// ---- Windows of the private display

struct Win {
    h: u32,
    pid: u32,
    exe: String,
    title: String,
}
struct Geo {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}
impl Geo {
    fn holds(&self, x: i32, y: i32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }
}

fn x<E>(_: E) -> String {
    NO_READ.into()
}

impl Desk {
    fn property(&self, w: u32, atom: impl Into<u32>, kind: impl Into<u32>) -> Option<GetPropertyReply> {
        self.x.get_property(false, w, atom.into(), kind.into(), 0, 1024).ok()?.reply().ok()
    }
    fn title(&self, w: u32) -> String {
        let new = self.property(w, self.atoms["_NET_WM_NAME"], self.atoms["UTF8_STRING"]).map(|p| String::from_utf8_lossy(&p.value).into_owned());
        new.filter(|t| !t.is_empty()).or_else(|| self.property(w, AtomEnum::WM_NAME, AtomEnum::ANY).map(|p| String::from_utf8_lossy(&p.value).into_owned())).unwrap_or_default()
    }
    // The X server itself says which process a window belongs to; a program cannot claim to be another.
    fn pid_of(&self, w: u32) -> Option<u32> {
        let spec = res::ClientIdSpec { client: w, mask: res::ClientIdMask::LOCAL_CLIENT_PID };
        let reply = self.x.res_query_client_ids(&[spec]).ok()?.reply().ok()?;
        reply.ids.first()?.value.first().copied()
    }
    // Shown windows from the bottom of the stack to the top, with whether each places itself (menus and lists do).
    fn shown(&self) -> Vec<(u32, bool)> {
        let kids = self.x.query_tree(self.root).ok().and_then(|c| c.reply().ok()).map(|t| t.children).unwrap_or_default();
        kids.into_iter()
            .filter_map(|w| {
                let a = self.x.get_window_attributes(w).ok()?.reply().ok()?;
                (a.map_state == MapState::VIEWABLE && a.class == WindowClass::INPUT_OUTPUT).then_some((w, a.override_redirect))
            })
            .collect()
    }
    fn listed(&self) -> Vec<u32> {
        self.shown().into_iter().filter(|&(w, own)| !own && !self.title(w).trim().is_empty()).map(|(w, _)| w).collect()
    }
    fn is_shown(&self, w: u32) -> bool {
        self.shown().iter().any(|&(h, _)| h == w)
    }
    // Menus and drop-down lists are windows of their own.
    fn popups(&self, w: &Win) -> Vec<u32> {
        self.shown().into_iter().filter(|&(h, own)| own && h != w.h && self.pid_of(h) == Some(w.pid)).map(|(h, _)| h).collect()
    }
    fn geometry(&self, w: u32) -> Res<Geo> {
        let g = self.x.get_geometry(w).map_err(x)?.reply().map_err(x)?;
        Ok(Geo { x: g.x.into(), y: g.y.into(), w: g.width.into(), h: g.height.into() })
    }
    fn raise(&self, w: &Win) -> Res<()> {
        let popups = self.popups(w);
        for h in std::iter::once(w.h).chain(popups) {
            self.x.configure_window(h, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE)).map_err(x)?;
        }
        self.x.flush().map_err(x)
    }

    fn window(&self, id: i64) -> Res<Win> {
        let h = u32::try_from(id).ok().filter(|&h| self.shown().iter().any(|&(w, own)| w == h && !own)).ok_or(NOT_OPEN)?;
        let pid = self.pid_of(h).ok_or(NOT_OPEN)?;
        if std::fs::metadata(format!("/proc/{pid}")).is_ok_and(|m| m.uid() != my_uid()) {
            return Err("That window runs as administrator, so Monk AI can't use it.".into());
        }
        let mut title = self.title(h);
        // A small dialog of a closed window is closed too.
        let owner = self.property(h, AtomEnum::WM_TRANSIENT_FOR, AtomEnum::WINDOW).and_then(|p| p.value32()?.next());
        if let Some(o) = owner.filter(|&o| o != h && o != self.root && o != 0) {
            title = format!("{title} ({})", self.title(o));
        }
        Ok(Win { h, pid, exe: program(pid).unwrap_or_default(), title })
    }
    // The window of a call that is about to do something: checked once more, right here.
    fn open_window(&self, args: &Value) -> Res<Win> {
        let w = self.window(num(args, "window")?)?;
        match gate::closed_app(&w.exe, &w.title, &[]) {
            Some(why) => Err(why.into()),
            None => Ok(w),
        }
    }

    fn facts(&self, c: &Call, action: &str, args: &mut Value) -> Res<(String, String)> {
        let w = self.window(num(args, "window")?)?;
        let closed = gate::closed_app(&w.exe, &w.title, &[]).is_some();
        args["dialog"] = json!(!closed && self.dialog(c, &w));
        match action {
            // A closed window is not read at all; the gate says why.
            "app.press" | "app.type" if !closed => {
                let live = self.find(c, &w, num(args, "n")?)?;
                args["name"] = json!(live.name);
                args["kind"] = json!(live.kind);
            }
            // What is really there, next to what the model says it clicks.
            "app.click" if !closed => args["name"] = json!(self.under(c, &w, num(args, "x")?, num(args, "y")?).unwrap_or_default()),
            "app.key" => args["name"] = json!(key_name(args["key"].as_str().unwrap_or(""))?),
            _ => {}
        }
        Ok((w.exe, w.title))
    }

    // A window that belongs to another one, or that has a dialog inside. One that cannot be read counts as a dialog.
    fn dialog(&self, c: &Call, w: &Win) -> bool {
        let first = |atom: u32, kind: AtomEnum| self.property(w.h, atom, kind).and_then(|p| p.value32()?.next());
        first(AtomEnum::WM_TRANSIENT_FOR.into(), AtomEnum::WINDOW).is_some_and(|o| o != 0 && o != w.h)
            || first(self.atoms["_NET_WM_WINDOW_TYPE"], AtomEnum::ATOM) == Some(self.atoms["_NET_WM_WINDOW_TYPE_DIALOG"])
            || self.nodes(c, w).map_or(true, |all| all.iter().any(|n| [role::ALERT, role::DIALOG, role::FILE_CHOOSER].contains(&n.role)))
    }

    // The name of the thing at a point of the last picture.
    fn under(&self, c: &Call, w: &Win, x: i64, y: i64) -> Option<String> {
        let (_, _, s) = lock(&PICTURES).get(&w.h).copied()?;
        let (g, real) = (self.visible(w.h).ok()?, self.geometry(w.h).ok()?);
        let (x, y) = (g.x - real.x + ((x as f64 + 0.5) / s) as i32, g.y - real.y + ((y as f64 + 0.5) / s) as i32);
        // The innermost comes last.
        self.snapshot(c, w).ok()?.into_iter().rev().find(|p| p.usable && self.extents(&p.node.el).is_some_and(|e| e.holds(x, y))).map(|p| p.name)
    }

    fn go(&self, c: &Call, action: &str, args: &Value) -> Res<Did> {
        match action {
            "apps.list" => self.list(),
            "app.open" => self.open(c, args),
            "app.look" => self.look(c, args),
            "app.press" => self.press(c, args),
            "app.type" => self.type_text(c, args),
            "app.key" => self.key(c, args),
            "app.picture" => self.picture(c, args),
            "app.click" => self.click(c, args),
            _ => Err("Jobs cannot do that.".into()),
        }
    }

    fn list(&self) -> Res<Did> {
        let mut out = Vec::new();
        for h in self.listed() {
            let title = self.title(h);
            let exe = self.pid_of(h).and_then(program).unwrap_or_else(|| "app".into());
            if gate::closed_app(&exe, &title, &[]).is_none() {
                out.push(format!("{h}, {exe}, {}", tidy(&title, 120)));
            }
        }
        Ok(Did { text: if out.is_empty() { "Jobs have no programs open yet. Open one with app.open.".into() } else { out.join("\n") }, outside: !out.is_empty(), ..Default::default() })
    }

    // Asks each window to close, and names those that stay.
    fn close_all(&self) -> Res<Vec<String>> {
        for h in self.listed() {
            let takes = self.property(h, self.atoms["WM_PROTOCOLS"], AtomEnum::ATOM).is_some_and(|p| p.value32().is_some_and(|mut v| v.any(|a| a == self.atoms["WM_DELETE_WINDOW"])));
            if takes {
                let ask = ClientMessageEvent::new(32, h, self.atoms["WM_PROTOCOLS"], [self.atoms["WM_DELETE_WINDOW"], 0, 0, 0, 0]);
                self.x.send_event(false, h, EventMask::NO_EVENT, ask).map_err(x)?;
            }
        }
        self.x.flush().map_err(x)?;
        let end = Instant::now() + Duration::from_secs(4);
        while !self.listed().is_empty() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(100));
        }
        Ok(self.listed().into_iter().map(|h| tidy(&self.title(h), 80)).collect())
    }

    // ---- Opening programs

    fn open(&self, c: &Call, args: &Value) -> Res<Did> {
        let t = |k: &str| args[k].as_str().unwrap_or("");
        let (name, file) = (t("name"), t("file"));
        let line: Option<(Vec<String>, Vec<(String, String)>)> = serde_json::from_str(t("line")).ok();
        let Some((argv, extra)) = line.filter(|l| !name.is_empty() && l.0.first().is_some_and(|f| f == file)) else { return Err("That program was not found.".into()) };
        let before = self.listed();
        let want = name.to_lowercase();
        let exe = t("program").to_lowercase();
        let like = |h: u32| self.title(h).to_lowercase().contains(&want) || self.pid_of(h).and_then(program).is_some_and(|p| p == exe);
        let open = before.iter().copied().find(|&h| like(h));
        if open.is_none() {
            c.act()?;
            let mut p = Command::new(&argv[0]);
            p.args(&argv[1..]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
            outside_appimage(&mut p);
            for k in USERS_OWN {
                p.env_remove(k);
            }
            p.envs(extra).envs(self.env.iter().cloned());
            if let Some(home) = dirs::home_dir() {
                p.current_dir(home);
            }
            p.spawn().map_err(|_| format!("{name} could not be started."))?;
        }
        let start = Instant::now();
        let mut found = open;
        let mut new: Vec<u32> = Vec::new();
        while found.is_none() && start.elapsed() < Duration::from_secs(10) {
            c.sleep(200)?;
            new = self.listed().into_iter().filter(|h| !before.contains(h)).collect();
            found = new.iter().copied().find(|&h| like(h));
        }
        // Or a window under a name of its own.
        let found = found.or_else(|| new.first().copied());
        let Some(h) = found else { return Ok(Did { text: format!("{name} was started, but no window showed up yet. Use apps.list."), ..Default::default() }) };
        // Some programs say what is in their window only a while after showing it. Not all ever do.
        if let Ok(w) = self.window(h.into()) {
            let end = Instant::now() + Duration::from_secs(8);
            while open.is_none() && self.tops(&w).is_err() && Instant::now() < end {
                c.sleep(200)?;
            }
        }
        let (title, exe) = (self.title(h), self.pid_of(h).and_then(program).unwrap_or(exe));
        if gate::closed_app(&exe, &title, &[]).is_some() {
            return Ok(Did { text: format!("{name} was opened, but its window is closed to jobs."), ..Default::default() });
        }
        let how = if open.is_some() { "It was already open." } else { "Opened." };
        Ok(Did { text: format!("{how} Window {h}: {}", tidy(&title, 120)), outside: true, ..Default::default() })
    }
}

// ---- The accessibility tree (AT-SPI)

// An element: who offers it on the accessibility bus, and where.
type Obj = (String, OwnedObjectPath);

const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const COMPONENT: &str = "org.a11y.atspi.Component";
const TEXT: &str = "org.a11y.atspi.Text";

// AtspiRole and AtspiStateType (atspi-constants.h).
mod role {
    pub const ALERT: u32 = 2;
    pub const CHECK_BOX: u32 = 7;
    pub const CHECK_MENU_ITEM: u32 = 8;
    pub const COMBO_BOX: u32 = 11;
    pub const DIALOG: u32 = 16;
    pub const FILE_CHOOSER: u32 = 19;
    pub const LABEL: u32 = 29;
    pub const LIST_ITEM: u32 = 32;
    pub const MENU: u32 = 33;
    pub const MENU_ITEM: u32 = 35;
    pub const PAGE_TAB: u32 = 37;
    pub const PASSWORD_TEXT: u32 = 40;
    pub const BUTTON: u32 = 43;
    pub const RADIO_BUTTON: u32 = 44;
    pub const RADIO_MENU_ITEM: u32 = 45;
    pub const SLIDER: u32 = 51;
    pub const SPIN_BUTTON: u32 = 52;
    pub const STATUS_BAR: u32 = 54;
    pub const TABLE_CELL: u32 = 56;
    pub const TERMINAL: u32 = 60;
    pub const TEXT: u32 = 61;
    pub const TOGGLE_BUTTON: u32 = 62;
    pub const PARAGRAPH: u32 = 73;
    pub const ENTRY: u32 = 79;
    pub const CAPTION: u32 = 81;
    pub const DOCUMENT_FRAME: u32 = 82;
    pub const HEADING: u32 = 83;
    pub const LINK: u32 = 88;
    pub const TREE_ITEM: u32 = 91;
    pub const DOCUMENTS: std::ops::RangeInclusive<u32> = 92..=96;
    pub const STATIC: u32 = 116;
    pub const BUTTON_MENU: u32 = 129;
    pub const SWITCH: u32 = 130;
}
mod state {
    pub const CHECKED: u32 = 4;
    pub const EDITABLE: u32 = 7;
    pub const FOCUSED: u32 = 12;
    pub const MULTI_LINE: u32 = 17;
    pub const PRESSED: u32 = 20;
    pub const SELECTED: u32 = 23;
    pub const SENSITIVE: u32 = 24;
    pub const SHOWING: u32 = 25;
    pub const VISIBLE: u32 = 30;
    pub const INDETERMINATE: u32 = 32;
    pub const READ_ONLY: u32 = 43;
}

#[derive(Clone)]
struct Node {
    el: Obj,
    role: u32,
    states: u64,
}
impl Node {
    fn is(&self, s: u32) -> bool {
        self.states & 1 << s != 0
    }
}

#[derive(Clone)]
struct Part {
    node: Node,
    // The real, whole name: the gate judges this, so it is never filled in or shortened.
    name: String,
    kind: String,
    usable: bool,
    line: String,
}
impl Entry for Part {
    fn usable(&self) -> bool {
        self.usable
    }
    fn line(&self) -> &str {
        &self.line
    }
}

// What is remembered between calls: plain facts only. Each numbered element as it was last shown.
struct Item {
    el: Obj,
    name: String,
    kind: String,
}
static ITEMS: LazyLock<Mutex<HashMap<(u32, u32), Vec<Item>>>> = LazyLock::new(Default::default);
// The last picture of a window: its size on screen and how much it was shrunk.
static PICTURES: LazyLock<Mutex<HashMap<u32, (i32, i32, f64)>>> = LazyLock::new(Default::default);
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// A number stays with its element for as long as the window is open. New elements get new numbers.
fn number(w: &Win, p: &Part) -> usize {
    let mut all = lock(&ITEMS);
    let items = all.entry((w.h, w.pid)).or_default();
    let now = Item { el: p.node.el.clone(), name: p.name.clone(), kind: p.kind.clone() };
    match items.iter().position(|x| x.el == p.node.el) {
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
fn shown_line(w: &Win, p: &Part) -> String {
    if p.usable { format!("{} {}", number(w, p), p.line) } else { p.line.clone() }
}
fn done(text: String) -> Res<Did> {
    Ok(Did { text, outside: true, ..Default::default() })
}

struct Before {
    lines: Vec<String>,
    windows: Vec<u32>,
}

impl Desk {
    fn call<B, R>(&self, el: &Obj, iface: &str, method: &str, body: &B) -> Res<R>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
        R: for<'d> serde::de::DeserializeOwned + zbus::zvariant::Type,
    {
        let m = self.a11y.call_method(Some(el.0.as_str()), &el.1, Some(iface), method, body).map_err(x)?;
        m.body().deserialize().map_err(x)
    }
    fn get(&self, el: &Obj, iface: &str, property: &str) -> Res<OwnedValue> {
        let m = self.a11y.call_method(Some(el.0.as_str()), &el.1, Some("org.freedesktop.DBus.Properties"), "Get", &(iface, property)).map_err(x)?;
        m.body().deserialize().map_err(x)
    }
    fn name(&self, el: &Obj) -> String {
        self.get(el, ACCESSIBLE, "Name").ok().and_then(|v| String::try_from(v).ok()).unwrap_or_default()
    }
    fn node(&self, el: Obj) -> Res<Node> {
        let role = self.call(&el, ACCESSIBLE, "GetRole", &())?;
        let words: Vec<u32> = self.call(&el, ACCESSIBLE, "GetState", &())?;
        let states = words.first().copied().unwrap_or(0) as u64 | (words.get(1).copied().unwrap_or(0) as u64) << 32;
        Ok(Node { el, role, states })
    }
    fn children(&self, el: &Obj) -> Vec<Obj> {
        self.call(el, ACCESSIBLE, "GetChildren", &()).unwrap_or_default()
    }
    fn interfaces(&self, el: &Obj) -> Vec<String> {
        self.call(el, ACCESSIBLE, "GetInterfaces", &()).unwrap_or_default()
    }
    fn has(&self, el: &Obj, iface: &str) -> bool {
        self.interfaces(el).iter().any(|i| i == iface)
    }
    fn text(&self, el: &Obj) -> Option<String> {
        if !self.has(el, TEXT) {
            return None;
        }
        self.call(el, TEXT, "GetText", &(0i32, -1i32)).ok()
    }
    // Where it is inside its window.
    fn extents(&self, el: &Obj) -> Option<Geo> {
        let (x, y, w, h): (i32, i32, i32, i32) = self.call(el, COMPONENT, "GetExtents", &(1u32,)).ok()?;
        (w > 0 && h > 0).then_some(Geo { x, y, w, h })
    }
    // A label some other element names this one with.
    fn labelled(&self, el: &Obj) -> String {
        let all: Vec<(u32, Vec<Obj>)> = self.call(el, ACCESSIBLE, "GetRelationSet", &()).unwrap_or_default();
        all.into_iter().find(|r| r.0 == 2).and_then(|r| r.1.first().map(|l| self.name(l))).unwrap_or_default()
    }

    // The part of the accessibility tree that is this window: its frame, and menus that are windows of their own.
    fn tops(&self, w: &Win) -> Res<Vec<Obj>> {
        let registry: Obj = ("org.a11y.atspi.Registry".into(), OwnedObjectPath::try_from("/org/a11y/atspi/accessible/root").map_err(x)?);
        let apps: Vec<Obj> = self.children(&registry);
        let pid = |bus: &str| -> Option<u32> {
            let m = self.a11y.call_method(Some("org.freedesktop.DBus"), "/org/freedesktop/DBus", Some("org.freedesktop.DBus"), "GetConnectionUnixProcessID", &(bus,)).ok()?;
            m.body().deserialize().ok()
        };
        let mine: Vec<&Obj> = apps.iter().filter(|a| pid(&a.0) == Some(w.pid)).collect();
        // A sandboxed program talks through a go-between, so then only the title can tell.
        let exact = !mine.is_empty();
        let frames: Vec<Obj> = if exact { mine } else { apps.iter().collect() }.into_iter().flat_map(|a| self.children(a)).collect();
        let title = self.title(w.h);
        let named = |f: &Obj| self.name(f) == title;
        let g = self.geometry(w.h)?;
        let chosen = frames.iter().position(|f| named(f)).or_else(|| {
            if !exact {
                return None;
            }
            let fits = |f: &Obj| self.extents(f).is_some_and(|e| (e.w, e.h) == (g.w, g.h));
            frames.iter().position(|f| fits(f)).or_else(|| (frames.len() == 1).then_some(0))
        });
        let Some(chosen) = chosen else { return Err(NO_READ.into()) };
        let mut out = vec![frames[chosen].clone()];
        // Frames of this program that are no window of their own are its open menus.
        if exact && !self.popups(w).is_empty() {
            let others: Vec<String> = self.listed().into_iter().filter(|&h| h != w.h).map(|h| self.title(h)).collect();
            out.extend(frames.iter().enumerate().filter(|(i, f)| *i != chosen && !others.contains(&self.name(f))).map(|(_, f)| f.clone()));
        }
        Ok(out)
    }

    // Every element on show, in reading order.
    fn nodes(&self, c: &Call, w: &Win) -> Res<Vec<Node>> {
        let mut open: Vec<Obj> = self.tops(w)?;
        open.reverse();
        let (mut out, mut looked) = (Vec::new(), 0);
        while let Some(el) = open.pop() {
            c.check()?;
            looked += 1;
            if looked > NODES {
                break;
            }
            let Ok(n) = self.node(el) else { continue };
            // A window with a terminal inside is a terminal.
            if n.role == role::TERMINAL {
                return Err("Terminals are closed to jobs.".into());
            }
            // What is not on show has nothing on show inside it.
            if !(n.is(state::SHOWING) && n.is(state::VISIBLE)) {
                continue;
            }
            open.extend(self.children(&n.el).into_iter().rev());
            out.push(n);
        }
        Ok(out)
    }

    fn describe(&self, n: &Node) -> Vec<Part> {
        use role::*;
        let mut name = self.name(&n.el);
        let part = |usable: bool, name: &str, kind: &str, line: String| Part { node: n.clone(), name: name.into(), kind: kind.into(), usable, line };
        let multiline = n.is(state::MULTI_LINE);
        let (word, kind) = match n.role {
            BUTTON | TOGGLE_BUTTON | BUTTON_MENU => ("button", "button"),
            CHECK_BOX | SWITCH => ("checkbox", "checkbox"),
            RADIO_BUTTON => ("radio button", "radiobutton"),
            MENU | MENU_ITEM | CHECK_MENU_ITEM | RADIO_MENU_ITEM => ("menu item", "menuitem"),
            COMBO_BOX => ("drop-down", "combobox"),
            SPIN_BUTTON => ("field", "spinner"),
            ENTRY => ("field", "edit"),
            TEXT if multiline => ("document", "document"),
            TEXT if n.is(state::EDITABLE) => ("field", "edit"),
            LINK => ("link", "hyperlink"),
            LIST_ITEM => ("list item", "listitem"),
            TABLE_CELL => ("list item", "dataitem"),
            PAGE_TAB => ("tab", "tabitem"),
            TREE_ITEM => ("tree item", "treeitem"),
            SLIDER => ("slider", "slider"),
            r if r == DOCUMENT_FRAME || DOCUMENTS.contains(&r) => ("document", "document"),
            PASSWORD_TEXT => ("password", "password"),
            LABEL | STATIC | PARAGRAPH | HEADING | CAPTION | STATUS_BAR | TEXT => {
                let shown = self.text(&n.el).filter(|t| !t.trim().is_empty()).unwrap_or(name.clone());
                return if shown.trim().is_empty() { vec![] } else { vec![part(false, &name, "text", format!("\"{}\"", tidy(&shown, 300)))] };
            }
            _ if !name.trim().is_empty() && self.has(&n.el, "org.a11y.atspi.Action") => ("button", "button"),
            _ => return vec![],
        };
        // GTK 4 never says ENABLED; SENSITIVE is what greyed out things lack.
        if !n.is(state::SENSITIVE) {
            return vec![];
        }
        if name.trim().is_empty() && matches!(kind, "edit" | "combobox" | "spinner" | "password" | "checkbox" | "slider") {
            name = self.labelled(&n.el);
        }
        let label = if name.trim().is_empty() { String::new() } else { format!(" \"{}\"", tidy(&name, 80)) };
        if kind == "password" {
            return vec![part(true, &name, "password", format!("password field{label} (closed)"))];
        }
        let mut line = format!("{word}{label}");
        if matches!(n.role, CHECK_BOX | SWITCH | TOGGLE_BUTTON | CHECK_MENU_ITEM) {
            line += if n.is(state::INDETERMINATE) {
                " (mixed)"
            } else if n.is(state::CHECKED) || n.is(state::PRESSED) {
                " (on)"
            } else {
                " (off)"
            };
        }
        match kind {
            "radiobutton" | "listitem" | "tabitem" | "treeitem" | "dataitem" if n.is(state::SELECTED) || (kind == "radiobutton" && n.is(state::CHECKED)) => line += " (selected)",
            "edit" | "combobox" | "spinner" => {
                if let Some(v) = self.text(&n.el) {
                    line += &format!(" = \"{}\"", tidy(&v, 200));
                }
            }
            _ => {}
        }
        if kind != "document" {
            return vec![part(true, &name, kind, line)];
        }
        let text = self.text(&n.el).unwrap_or_default();
        let editable = n.is(state::EDITABLE) && !n.is(state::READ_ONLY);
        let mut out = vec![part(editable, &name, "document", line)];
        out.extend(text.split(['\r', '\n']).filter(|l| !l.trim().is_empty()).map(|l| part(false, "", "text", format!("\"{}\"", tidy(l, 300)))));
        out
    }

    fn snapshot(&self, c: &Call, w: &Win) -> Res<Vec<Part>> {
        let mut out = Vec::new();
        for n in self.nodes(c, w)? {
            c.check()?;
            let parts = self.describe(&n);
            // A button or menu item is said once; the label inside it is not a second thing.
            let repeats = matches!(parts.first(), Some(p) if p.kind == "text" && out.last().is_some_and(|o: &Part| o.name == p.name));
            if !repeats {
                out.extend(parts);
            }
        }
        Ok(out)
    }

    fn find(&self, c: &Call, w: &Win, n: i64) -> Res<Part> {
        let item = usize::try_from(n - 1).ok().and_then(|i| lock(&ITEMS).get(&(w.h, w.pid))?.get(i).map(|x| (x.el.clone(), x.name.clone(), x.kind.clone())));
        let Some((el, name, kind)) = item else { return Err("There is no such number. Use app.look on this window first.".into()) };
        c.check()?;
        let node = self.nodes(c, w)?.into_iter().find(|n| n.el == el).ok_or(GONE)?;
        let p = self.describe(&node).into_iter().find(|p| p.usable).ok_or(GONE)?;
        // Lists reuse their rows: the number means what was shown under it, nothing else.
        if p.name != name || p.kind != kind {
            return Err(CHANGED.into());
        }
        Ok(p)
    }

    // The element asked about, if it is still what the user was shown.
    fn same(&self, c: &Call, w: &Win, args: &Value) -> Res<Part> {
        let p = self.find(c, w, num(args, "n")?)?;
        if args["name"].as_str() != Some(p.name.as_str()) || args["kind"].as_str() != Some(p.kind.as_str()) {
            return Err(CHANGED.into());
        }
        if p.kind == "password" || p.node.role == role::PASSWORD_TEXT {
            return Err(SECRET.into());
        }
        Ok(p)
    }

    fn look(&self, c: &Call, args: &Value) -> Res<Did> {
        let w = self.open_window(args)?;
        let mut parts = self.snapshot(c, &w);
        // Some programs only build their list once somebody asks for it.
        if parts.as_ref().map_or(true, |p| p.iter().filter(|p| p.usable).count() < 3) {
            c.sleep(1000)?;
            parts = self.snapshot(c, &w);
        }
        // A program without an accessibility tree can still be seen in a picture.
        let parts = match parts {
            Err(e) if e == NO_READ => vec![],
            p => p?,
        };
        let out = listing(&parts, args["find"].as_str().unwrap_or(""), |p| shown_line(&w, p));
        done(format!("Window {}: {}\n{}", w.h, tidy(&w.title, 120), out))
    }

    // ---- What changed

    fn before(&self, c: &Call, w: &Win) -> Res<Before> {
        Ok(Before { lines: self.snapshot(c, w).unwrap_or_default().into_iter().map(|p| p.line).collect(), windows: self.listed() })
    }

    // Waits until the window holds still (3 s at most) and says what is different.
    fn changes(&self, c: &Call, w: &Win, old: &Before) -> Res<String> {
        let end = Instant::now() + Duration::from_secs(3);
        let mut parts: Vec<Part> = Vec::new();
        let mut last: Vec<String> = Vec::new();
        for round in 0.. {
            c.sleep(300)?;
            if !self.is_shown(w.h) {
                break;
            }
            parts = self.snapshot(c, w).unwrap_or_default();
            let lines: Vec<String> = parts.iter().map(|p| p.line.clone()).collect();
            let still = round > 0 && lines == last;
            last = lines;
            if still || Instant::now() > end {
                break;
            }
        }
        let mut new_windows = Vec::new();
        for h in self.listed().into_iter().filter(|h| !old.windows.contains(h) && self.pid_of(*h) == Some(w.pid)) {
            let title = self.title(h);
            if gate::closed_app(&w.exe, &title, &[]).is_none() {
                new_windows.push((h as isize, title));
            }
        }
        Ok(difference(&new_windows, !self.is_shown(w.h), &old.lines, &last, |i| shown_line(w, &parts[i])))
    }

    fn press(&self, c: &Call, args: &Value) -> Res<Did> {
        let w = self.open_window(args)?;
        let old = self.before(c, &w)?;
        let p = self.same(c, &w, args)?;
        c.act()?;
        let sure = self.invoke(&p)?;
        let what = self.changes(c, &w, &old)?;
        done(if sure { what } else { format!("The program did not confirm the press.\n{what}") })
    }

    // Through the accessibility service: works behind other windows and leaves the mouse alone. Only one action is ever
    // tried, because one that reports an error may still have happened. False: it reported one.
    fn invoke(&self, p: &Part) -> Res<bool> {
        const ACTION: &str = "org.a11y.atspi.Action";
        let el = &p.node.el;
        let has = self.interfaces(el);
        let count = if has.iter().any(|i| i == ACTION) { self.get(el, ACTION, "NActions").ok().and_then(|v| i32::try_from(v).ok()).unwrap_or(0) } else { 0 };
        if count > 0 {
            let names: Vec<String> = (0..count.min(8)).map(|i| self.call::<_, String>(el, ACTION, "GetName", &(i,)).unwrap_or_default().to_lowercase()).collect();
            let pick = ["click", "press", "activate", "toggle"].iter().find_map(|want| names.iter().position(|n| n == want)).unwrap_or(0);
            return Ok(self.call(el, ACTION, "DoAction", &(pick as i32,)).unwrap_or(false));
        }
        // Rows and tabs without an action of their own are chosen through what holds them.
        let holder: Option<(String, OwnedObjectPath)> = self.get(el, ACCESSIBLE, "Parent").ok().and_then(|v| v.try_into().ok());
        let at: Option<i32> = self.call(el, ACCESSIBLE, "GetIndexInParent", &()).ok();
        if let (Some(holder), Some(at)) = (holder, at.filter(|&i| i >= 0)) {
            if self.has(&holder, "org.a11y.atspi.Selection") {
                return Ok(self.call(&holder, "org.a11y.atspi.Selection", "SelectChild", &(at,)).unwrap_or(false));
            }
        }
        Err("That item cannot be pressed this way. Use app.picture and app.click.".into())
    }

    // ---- Typing, keys and the mouse, all of them the private display's own

    fn focus(&self, w: &Win) -> Res<()> {
        self.raise(w)?;
        self.x.set_input_focus(InputFocus::PARENT, w.h, x11rb::CURRENT_TIME).map_err(x)?.check().map_err(x)
    }
    fn fake(&self, kind: u8, detail: u8, at: (i16, i16)) -> Res<()> {
        self.x.xtest_fake_input(kind, detail, x11rb::CURRENT_TIME, self.root, at.0, at.1, 0).map_err(x)?;
        Ok(())
    }
    fn settled(&self) -> Res<()> {
        self.x.sync().map_err(x)
    }
    // The key that gives this symbol, and whether it needs Shift. A symbol no key has is put on a spare key.
    fn keycode(&self, sym: u32) -> Res<(u8, bool)> {
        let setup = self.x.setup();
        let (min, max) = (setup.min_keycode, setup.max_keycode);
        let map = self.x.get_keyboard_mapping(min, max - min + 1).map_err(x)?.reply().map_err(x)?;
        let per = map.keysyms_per_keycode as usize;
        let rows = || map.keysyms.chunks(per).enumerate();
        for shift in [false, true] {
            if let Some((i, _)) = rows().find(|(_, k)| k.get(shift as usize) == Some(&sym)) {
                return Ok((min + i as u8, shift));
            }
        }
        let (i, _) = rows().filter(|(_, k)| k.iter().all(|&s| s == 0) || k[0] >= 0x0100_0000).last().ok_or("The program did not take that key.")?;
        let code = min + i as u8;
        self.x.change_keyboard_mapping(1, code, 2, &[sym, sym]).map_err(x)?;
        self.settled()?;
        // The program reads the new layout when told, which takes it a moment.
        std::thread::sleep(Duration::from_millis(30));
        Ok((code, false))
    }
    fn tap(&self, sym: u32, ctrl: bool) -> Res<()> {
        let (code, shift) = self.keycode(sym)?;
        let mut held = Vec::new();
        if ctrl {
            held.push(self.keycode(0xffe3)?.0);
        }
        if shift {
            held.push(self.keycode(0xffe1)?.0);
        }
        for &k in &held {
            self.fake(KEY_PRESS_EVENT, k, (0, 0))?;
        }
        self.fake(KEY_PRESS_EVENT, code, (0, 0))?;
        self.fake(KEY_RELEASE_EVENT, code, (0, 0))?;
        for &k in held.iter().rev() {
            self.fake(KEY_RELEASE_EVENT, k, (0, 0))?;
        }
        self.settled()
    }
    fn letters(&self, c: &Call, text: &str) -> Res<()> {
        for ch in text.chars() {
            c.act()?;
            let u = ch as u32;
            let sym = match ch {
                '\n' => 0xff0d,
                '\t' => 0xff09,
                _ if (0x20..0x7f).contains(&u) || (0xa0..0x100).contains(&u) => u,
                _ => 0x0100_0000 + u,
            };
            self.tap(sym, false)?;
            std::thread::sleep(Duration::from_millis(3));
        }
        Ok(())
    }
    // A mouse click at a point of the screen.
    fn point(&self, c: &Call, at: (i32, i32)) -> Res<()> {
        let at = (at.0 as i16, at.1 as i16);
        c.act()?;
        self.fake(MOTION_NOTIFY_EVENT, 0, at)?;
        self.fake(BUTTON_PRESS_EVENT, 1, at)?;
        self.fake(BUTTON_RELEASE_EVENT, 1, at)?;
        self.settled()
    }
    // Is a password box at this point of the window, or does one have the keyboard?
    fn secret(&self, c: &Call, w: &Win, at: Option<(i32, i32)>) -> Res<bool> {
        let nodes = match self.nodes(c, w) {
            Err(e) if e == NO_READ => return Ok(false),
            n => n?,
        };
        Ok(nodes.iter().filter(|n| n.role == role::PASSWORD_TEXT).any(|n| match at {
            Some((x, y)) => self.extents(&n.el).is_none_or(|e| e.holds(x, y)),
            None => n.is(state::FOCUSED),
        }))
    }

    // Gives a field the keyboard, for programs that cannot be handed the text directly.
    fn take_keyboard(&self, c: &Call, w: &Win, el: &Obj) -> Res<()> {
        self.focus(w)?;
        let focused = |d: &Desk| d.node(el.clone()).is_ok_and(|n| n.is(state::FOCUSED));
        let _: Res<bool> = self.call(el, COMPONENT, "GrabFocus", &());
        c.sleep(100)?;
        if !focused(self) {
            let (e, g) = (self.extents(el).ok_or(NOT_OPEN)?, self.geometry(w.h)?);
            self.point(c, (g.x + e.x + e.w / 2, g.y + e.y + e.h / 2))?;
            c.sleep(150)?;
        }
        if focused(self) { Ok(()) } else { Err("Nothing was typed: that field would not take the keyboard.".into()) }
    }

    fn type_text(&self, c: &Call, args: &Value) -> Res<Did> {
        const EDIT: &str = "org.a11y.atspi.EditableText";
        let w = self.open_window(args)?;
        let text = args["text"].as_str().ok_or("Give the text to type.")?.replace("\r\n", "\n").replace('\r', "\n");
        let add = args["add"].as_bool().unwrap_or(args["add"] == "true");
        if text.chars().count() > TYPE_MAX || text.chars().any(|x| x.is_control() && x != '\n' && x != '\t') {
            return Err(format!("Type at most {TYPE_MAX} characters of plain text."));
        }
        let p = self.same(c, &w, args)?;
        let el = &p.node.el;
        let direct = self.has(el, EDIT);
        if !matches!(p.kind.as_str(), "edit" | "document" | "combobox" | "spinner") && !direct {
            return Err("That is not a field.".into());
        }
        if p.node.is(state::READ_ONLY) || (p.kind != "combobox" && !p.node.is(state::EDITABLE)) {
            return Err("That field cannot be changed.".into());
        }
        let multiline = p.node.is(state::MULTI_LINE);
        if text.contains('\n') && !multiline && p.kind != "document" {
            return Err("That field holds one line only, so text with a line break was not typed.".into());
        }
        let had = plain(&self.text(el).unwrap_or_default());
        let want = if add { format!("{had}{text}") } else { text.clone() };
        if !direct && text.chars().count() > KEYS_MAX {
            return Err(format!("This field takes at most {KEYS_MAX} characters at a time."));
        }
        c.act()?;
        let set = direct && self.call::<_, bool>(el, EDIT, "SetTextContents", &(want.as_str(),)).unwrap_or(false);
        // Some say yes and do nothing.
        if set {
            c.sleep(100)?;
        }
        if !set || self.text(el).is_some_and(|now| plain(&now) == had && had != plain(&want)) {
            // By keys. Enter and Tab can send or leave, so only a real many-line box gets Enter and nothing gets Tab.
            if text.contains('\t') || (text.contains('\n') && !multiline) {
                return Err("This field can only be typed into key by key, so text with a line break or a tab was not typed.".into());
            }
            if text.chars().count() > KEYS_MAX {
                return Err(format!("This field takes at most {KEYS_MAX} characters at a time."));
            }
            self.take_keyboard(c, &w, el)?;
            if self.secret(c, &w, None)? {
                return Err(SECRET.into());
            }
            if add {
                self.tap(0xff57, true)?;
            } else {
                self.tap('a' as u32, true)?;
                if text.is_empty() {
                    self.tap(0xffff, false)?;
                }
            }
            self.letters(c, &text)?;
        }
        c.sleep(250)?;
        done(typed(self.text(el), &want))
    }

    fn key(&self, c: &Call, args: &Value) -> Res<Did> {
        let w = self.open_window(args)?;
        let name = key_name(args["key"].as_str().unwrap_or(""))?;
        let old = self.before(c, &w)?;
        let sym = match name {
            "enter" => 0xff0d,
            "escape" => 0xff1b,
            "tab" => 0xff09,
            "backspace" => 0xff08,
            "left" => 0xff51,
            "up" => 0xff52,
            "right" => 0xff53,
            "down" => 0xff54,
            "page up" => 0xff55,
            "page down" => 0xff56,
            "home" => 0xff50,
            "end" => 0xff57,
            "delete" => 0xffff,
            ctrl => ctrl.as_bytes()[5] as u32,
        };
        self.focus(&w)?;
        if self.secret(c, &w, None)? {
            return Err(SECRET.into());
        }
        c.act()?;
        self.tap(sym, name.starts_with("ctrl+"))?;
        done(self.changes(c, &w, &old)?)
    }

    // ---- Pictures and clicks

    // The part of a window that is on the private screen.
    fn visible(&self, w: u32) -> Res<Geo> {
        let g = self.geometry(w)?;
        let (x0, y0) = (g.x.max(0), g.y.max(0));
        let (x1, y1) = ((g.x + g.w).min(SCREEN.0.into()), (g.y + g.h).min(SCREEN.1.into()));
        if x1 <= x0 || y1 <= y0 {
            return Err("That window has no size right now.".into());
        }
        Ok(Geo { x: x0, y: y0, w: x1 - x0, h: y1 - y0 })
    }

    fn picture(&self, c: &Call, args: &Value) -> Res<Did> {
        let w = self.open_window(args)?;
        // Nothing keeps covered parts, so the window comes to the front first and is given time to draw.
        self.raise(&w)?;
        c.sleep(300)?;
        let g = self.visible(w.h)?;
        let fail = |_| "Monk AI could not take a picture of that window.".to_string();
        let shot = self.x.get_image(ImageFormat::Z_PIXMAP, self.root, g.x as i16, g.y as i16, g.w as u16, g.h as u16, !0);
        let shot = shot.map_err(|_| fail(()))?.reply().map_err(|_| fail(()))?;
        if shot.data.len() < g.w as usize * g.h as usize * 4 {
            return Err(fail(()));
        }
        let s = scale(g.w, g.h);
        let (nw, nh) = (((g.w as f64 * s).round() as u32).max(1), ((g.h as f64 * s).round() as u32).max(1));
        let rgb = shrink(&shot.data, g.w as usize, g.h as usize, nw as usize, nh as usize);
        let path = save_png(&rgb, nw, nh)?;
        lock(&PICTURES).insert(w.h, (g.w, g.h, s));
        done(json!({ "file": path, "width": nw, "height": nh, "scale": s }).to_string())
    }

    fn click(&self, c: &Call, args: &Value) -> Res<Did> {
        let w = self.open_window(args)?;
        let (x_, y) = (num(args, "x")?, num(args, "y")?);
        let seen = lock(&PICTURES).get(&w.h).copied();
        let Some((pw, ph, s)) = seen else { return Err("Take a picture of the window first.".into()) };
        self.focus(&w)?;
        c.sleep(100)?;
        let old = self.before(c, &w)?;
        let g = self.visible(w.h)?;
        if (g.w, g.h) != (pw, ph) {
            return Err("The window changed size since the picture. Take a new one.".into());
        }
        let at = (g.x + ((x_ as f64 + 0.5) / s) as i32, g.y + ((y as f64 + 0.5) / s) as i32);
        if x_ < 0 || y < 0 || !g.holds(at.0, at.1) {
            return Err("That point is outside the picture.".into());
        }
        // The topmost window at that point must be this one, or its own menu.
        let top = self.shown().into_iter().rev().map(|(h, _)| h).find(|&h| self.geometry(h).is_ok_and(|r| r.holds(at.0, at.1)));
        if !top.is_some_and(|t| t == w.h || self.popups(&w).contains(&t)) {
            return Err("Another window is in the way at that point, so nothing was clicked.".into());
        }
        let real = self.geometry(w.h)?;
        if self.secret(c, &w, Some((at.0 - real.x, at.1 - real.y)))? {
            return Err(SECRET.into());
        }
        self.point(c, at)?;
        done(self.changes(c, &w, &old)?)
    }
}

#[cfg(test)]
mod tests;
