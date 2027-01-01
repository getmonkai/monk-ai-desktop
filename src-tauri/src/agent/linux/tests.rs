use std::collections::HashSet;
use std::os::unix::net::UnixListener;
use std::sync::atomic::AtomicUsize;

use super::*;

const NAME: &str = "Text Editor";

#[test]
fn exec_lines_are_read_by_the_spec() {
    let a = |s: &str| arguments(s, NAME);
    let v = |s: &[&str]| Some(s.iter().map(|x| x.to_string()).collect::<Vec<_>>());
    assert_eq!(a("mousepad %U"), v(&["mousepad"]));
    assert_eq!(a("\"/opt/My App/run\" --name=%c %i %f --x"), v(&["/opt/My App/run", "--name=Text Editor", "--x"]));
    assert_eq!(a("a \"b \\\"c\\\" \\$d\" 100%% \"\""), v(&["a", "b \"c\" $d", "100%", ""]));
    // Nothing is a shell.
    assert_eq!(a("prog ; rm -rf $HOME"), v(&["prog", ";", "rm", "-rf", "$HOME"]));
    assert_eq!(a("a \"open"), None);
    assert_eq!(a("  "), None);
    assert_eq!(unescape(r"a\sb\\c\d"), r"a b\c\d");
}

#[test]
fn a_shortcut_that_a_job_must_not_see() {
    let file = |more: &str| format!("[Desktop Entry]\nType=Application\nName=X\nName[de]=Y\nExec=x\n{more}\n[Desktop Action n]\nName=Other\nExec=other\n");
    let e = entry(&file("")).unwrap();
    assert_eq!((e.name.as_str(), e.exec.as_str()), ("X", "x"));
    for hidden in ["NoDisplay=true", "Hidden=true", "Terminal=true"] {
        assert!(entry(&file(hidden)).is_none(), "{hidden}");
    }
    assert!(entry("[Desktop Entry]\nType=Link\nName=X\nExec=x").is_none());
}

#[test]
fn wrappers_are_seen_through_or_refused() {
    let u = |s: &str| unwrap(arguments(s, NAME).unwrap()).map(|s| (s.names, s.argv[0].clone(), s.env));
    let names = |s: &str| u(s).map(|x| x.0);
    let is = |s: &str, want: &[&str]| assert_eq!(names(s).unwrap(), want, "{s}");
    is("/usr/bin/flatpak run --branch=stable --arch=aarch64 --command=keepassxc --file-forwarding org.keepassxc.KeePassXC @@ %f @@", &["keepassxc", "keepassxc"]);
    is("flatpak run org.gnome.Nautilus", &["nautilus", "nautilus"]);
    is("env BAMF_DESKTOP_FILE_HINT=/x/gimp.desktop /usr/bin/gimp %u", &["gimp"]);
    is("python3 /usr/share/tool/tool.py", &["tool.py"]);
    is("/usr/bin/google-chrome-stable %U", &["chrome"]);
    is("libreoffice --writer", &["soffice.bin"]);
    for unclear in ["snap run gimp", "sh -c 'x'", "bash /x.sh", "env -u A x", "env A=1", "env env x", "pkexec gparted", "python3 -c x", "python3 -m x", "java -jar x.jar", "xdg-open http://x", "wine x.exe", "flatpak list"] {
        assert!(names(unclear).is_none(), "{unclear}");
    }
    // A shortcut cannot point a program back at the user's screen.
    let (_, argv, env) = u("env DISPLAY=:0 WAYLAND_DISPLAY=wayland-0 GDK_BACKEND=wayland XDG_RUNTIME_DIR=/run/user/1 LANG=C mousepad").unwrap();
    assert_eq!((argv.as_str(), env), ("mousepad", vec![("LANG".to_string(), "C".to_string())]));
}

#[test]
fn snaps_and_the_appimage_are_kept_out() {
    let file = std::env::temp_dir().join(format!("monk-desktop-shim-{:x}", rand::random::<u64>()));
    std::fs::write(&file, "#!/bin/sh\nexec /snap/bin/firefox \"$@\"\n").unwrap();
    assert!(is_snap(&file) && is_snap(Path::new("/snap/bin/firefox")) && !is_snap(Path::new("/bin/ls")));
    std::fs::remove_file(file).unwrap();
    assert_eq!(without("/tmp/.mount_x", "/tmp/.mount_x/usr/bin:/usr/bin").as_deref(), Some("/usr/bin"));
    assert_eq!(without("/tmp/.mount_x", "/tmp/.mount_x/usr/lib"), None);
}

#[test]
fn a_script_is_called_by_its_own_name() {
    let a = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    assert_eq!(program_name("/usr/bin/python3.14", &a(&["python3", "-u", "/usr/bin/terminator"])), "terminator");
    assert_eq!(program_name("/usr/lib/firefox/firefox-bin (deleted)", &a(&["x"])), "firefox");
    assert_eq!(program_name("/usr/bin/gnome-calculator", &a(&[])), "gnome-calculator");
}

#[test]
fn the_first_folder_wins_and_closed_names_win() {
    let root = std::env::temp_dir().join(format!("monk-desktop-test-{:x}", rand::random::<u64>()));
    let (a, b) = (root.join("a"), root.join("b"));
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(b.join("sub")).unwrap();
    let put = |p: PathBuf, name: &str, exec: &str, more: &str| std::fs::write(p, format!("[Desktop Entry]\nType=Application\nName={name}\nExec={exec}\n{more}")).unwrap();
    put(a.join("one.desktop"), "Hidden One", "ls", "Hidden=true");
    put(b.join("one.desktop"), "Shown Again", "ls", "");
    put(b.join("sub/two.desktop"), "Lister", "ls %F", "");
    put(b.join("three.desktop"), "Script", "sh -c x", "");
    put(b.join("four.desktop"), "Gone", "no-such-program-here", "");
    put(b.join("five.desktop"), "Not Here", "ls", "TryExec=no-such-program-here");
    put(b.join("six.desktop"), "Boxed", "flatpak run --command=thing org.gnome.Nautilus", "");
    let apps = installed_in(&[a, b]);
    let got: Vec<(&str, &str, bool)> = apps.iter().map(|a| (a.name.as_str(), a.exe.as_str(), a.file.is_empty())).collect();
    assert!(got.contains(&("Lister", "ls", false)), "{got:?}");
    assert!(got.contains(&("Script", "sh", true)), "{got:?}");
    assert!(got.iter().all(|g| !["Hidden One", "Shown Again", "Gone", "Not Here"].contains(&g.0)), "{got:?}");
    if find_in_path("flatpak").is_some() {
        assert!(got.contains(&("Boxed", "nautilus", false)), "{got:?}");
    }
    std::fs::remove_dir_all(root).unwrap();
}

// ---- Real programs. cargo test agent::linux -- --ignored --test-threads=1 --nocapture
// Needs xvfb, dbus, at-spi2-core, mousepad, featherpad, gnome-calculator, zenity, python3-pyqt6 and xterm.

// Not a test: what command() starts while testing.
#[test]
#[ignore]
fn the_helper_itself() {
    if std::env::args().any(|a| a == "--exact") {
        serve();
    }
}

const GO: &dyn Fn() -> bool = &|| false;

// A second Xvfb plays the user's screen, with a window that has the keyboard and owns both selections. Their Wayland
// socket and session bus are listening sockets here, which count whoever knocks.
struct User {
    server: Child,
    x: Arc<RustConnection>,
    window: u32,
    knocks: Arc<AtomicUsize>,
    home: PathBuf,
}
impl User {
    fn new() -> User {
        // A test that failed must not leave its helper to the next one.
        host().helper = None;
        let home = std::env::temp_dir().join(format!("monk-user-{:x}", rand::random::<u64>()));
        std::fs::DirBuilder::new().mode(0o700).create(&home).unwrap();
        let mut server = xvfb().spawn().unwrap();
        let display = format!(":{}", first_line(server.stdout.take().unwrap()).unwrap());
        let knocks = Arc::new(AtomicUsize::new(0));
        for name in ["wayland-0", "user-bus"] {
            let door = UnixListener::bind(home.join(name)).unwrap();
            let k = knocks.clone();
            std::thread::spawn(move || {
                for _ in door.incoming() {
                    k.fetch_add(1, SeqCst);
                }
            });
        }
        // Everything this test process starts inherits the user's session, as Monk AI would have it.
        unsafe {
            std::env::set_var("DISPLAY", &display);
            std::env::set_var("WAYLAND_DISPLAY", "wayland-0");
            std::env::set_var("XDG_RUNTIME_DIR", &home);
            std::env::set_var("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={}/user-bus", home.display()));
            std::env::set_var("HOME", &home);
        }
        let (x, screen) = x11rb::connect(Some(&display)).unwrap();
        let root = x.setup().roots[screen].root;
        let window = x.generate_id().unwrap();
        x.create_window(0, window, root, 10, 10, 200, 100, 0, WindowClass::INPUT_OUTPUT, 0, &CreateWindowAux::new()).unwrap();
        x.map_window(window).unwrap();
        x.set_input_focus(InputFocus::PARENT, window, x11rb::CURRENT_TIME).unwrap();
        for name in ["CLIPBOARD", "PRIMARY"] {
            let atom = x.intern_atom(false, name.as_bytes()).unwrap().reply().unwrap().atom;
            x.set_selection_owner(window, atom, x11rb::CURRENT_TIME).unwrap();
        }
        x.sync().unwrap();
        User { server, x: Arc::new(x), window, knocks, home }
    }

    // What the user would notice.
    fn watch(&self, what: &'static str) -> Watch {
        let (x, mine, end) = (self.x.clone(), self.window, Arc::new(AtomicBool::new(false)));
        let e = end.clone();
        let knocks = self.knocks.clone();
        let root = x.setup().roots[0].root;
        let old: HashSet<u32> = x.query_tree(root).unwrap().reply().unwrap().children.into_iter().collect();
        let t = std::thread::spawn(move || {
            let atom = |n: &str| x.intern_atom(false, n.as_bytes()).unwrap().reply().unwrap().atom;
            let selections = [atom("CLIPBOARD"), atom("PRIMARY")];
            let (mut new, mut moved, mut taken, mut looks) = (HashSet::new(), 0, 0, 0);
            while !e.load(SeqCst) {
                new.extend(x.query_tree(root).unwrap().reply().unwrap().children.into_iter().filter(|w| !old.contains(w)));
                moved += (x.get_input_focus().unwrap().reply().unwrap().focus != mine) as u32;
                taken += selections.iter().filter(|&&s| x.get_selection_owner(s).unwrap().reply().unwrap().owner != mine).count();
                looks += 1;
                std::thread::sleep(Duration::from_millis(5));
            }
            (new.len(), moved, taken, looks)
        });
        Watch { what, end, t, knocks }
    }
}
impl Drop for User {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
        let _ = std::fs::remove_dir_all(&self.home);
    }
}
struct Watch {
    what: &'static str,
    end: Arc<AtomicBool>,
    t: std::thread::JoinHandle<(usize, u32, usize, usize)>,
    knocks: Arc<AtomicUsize>,
}
impl Watch {
    fn end(self) {
        self.end.store(true, SeqCst);
        let (new, moved, taken, looks) = self.t.join().unwrap();
        let knocks = self.knocks.load(SeqCst);
        println!("   {}: new windows on the user's screen {new}, focus changes {moved}, selections taken {taken}, knocks on their Wayland or bus {knocks}, {looks} looks", self.what);
        assert_eq!((new, moved, taken, knocks), (0, 0, 0, 0), "{}", self.what);
    }
}

fn act(action: &str, mut args: Value) -> Res<String> {
    let app = if action == "apps.list" { None } else { facts(action, &mut args)? };
    if let Some((exe, title)) = app {
        if let Some(why) = gate::closed_app(&exe, &title, &[]) {
            return Err(why.into());
        }
        args["program"] = json!(exe.to_lowercase());
    }
    go(action, &args, GO).map(|d| d.text)
}
fn opened(name: &str) -> i64 {
    let t = act("app.open", json!({ "app": name })).unwrap();
    println!("{t}");
    t.split("Window ").nth(1).and_then(|x| x.split(':').next()).and_then(|x| x.trim().parse().ok()).expect("no window")
}
fn look(window: i64) -> String {
    let t = act("app.look", json!({ "window": window })).unwrap();
    println!("{t}");
    t
}
// The number of the line that is exactly this after its number, or starts so.
fn nth(seen: &str, start: &str) -> i64 {
    let all: Vec<(i64, &str)> = seen.lines().filter_map(|l| l.split_once(' ').and_then(|(n, r)| Some((n.parse().ok()?, r)))).collect();
    all.iter().find(|(_, r)| *r == start).or_else(|| all.iter().find(|(_, r)| r.starts_with(start))).unwrap_or_else(|| panic!("no {start} in {seen}")).0
}
fn say(t: Res<String>) -> String {
    let t = t.unwrap_or_else(|e| format!("no: {e}"));
    println!("{t}");
    t
}
// Looks at the window and presses what is shown under these words.
fn press(window: i64, what: &str) -> String {
    let n = nth(&look(window), what);
    say(act("app.press", json!({ "window": window, "n": n })))
}
fn picture(window: i64) -> (u64, u64) {
    let pic: Value = serde_json::from_str(&act("app.picture", json!({ "window": window })).unwrap()).unwrap();
    let file = pic["file"].as_str().unwrap();
    let bytes = std::fs::read(file).unwrap();
    assert!(bytes.starts_with(b"\x89PNG") && bytes.len() > 100);
    if let Ok(to) = std::env::var("MONK_KEEP_PICTURES") {
        std::fs::copy(file, format!("{to}/{window}.png")).unwrap();
    }
    std::fs::remove_file(file).unwrap();
    println!("   picture {}x{}, {} bytes", pic["width"], pic["height"], bytes.len());
    (pic["width"].as_u64().unwrap(), pic["height"].as_u64().unwrap())
}
fn end_of_job() {
    println!("   closed, left open: {:?}", close());
    // The next program starts on a fresh display, as a new run of Monk AI would.
    host().helper = None;
}

#[test]
#[ignore]
fn programs_work_unseen() {
    let user = User::new();

    // GTK 3: a text editor.
    let w = user.watch("mousepad");
    let pad = opened("Mousepad");
    let text = nth(&look(pad), "document");
    assert!(say(act("app.type", json!({ "window": pad, "n": text, "text": "abc" }))).contains("reads \"abc\""));
    assert!(say(act("app.type", json!({ "window": pad, "n": text, "text": " def\nünï €", "add": true }))).contains("reads \"abc def ünï €\""));
    assert!(say(act("app.key", json!({ "window": pad, "key": "backspace" }))).contains("ünï"));
    // A menu, and copying: the clipboard is the private one.
    press(pad, "menu item \"Edit\"");
    press(pad, "menu item \"Select All\"");
    press(pad, "menu item \"Edit\"");
    press(pad, "menu item \"Copy\"");
    say(act("app.key", json!({ "window": pad, "key": "ctrl+a" })));
    let (wide, high) = picture(pad);
    say(act("app.click", json!({ "window": pad, "x": wide / 2, "y": high / 2 })));
    assert!(say(act("apps.list", json!({}))).contains("mousepad"));
    end_of_job();
    w.end();

    // Qt: another one.
    let w = user.watch("featherpad");
    let pad = opened("FeatherPad");
    let text = nth(&look(pad), "document");
    assert!(say(act("app.type", json!({ "window": pad, "n": text, "text": "hello" }))).contains("reads \"hello\""));
    assert!(say(act("app.type", json!({ "window": pad, "n": text, "text": " world", "add": true }))).contains("reads \"hello world\""));
    assert!(say(act("app.key", json!({ "window": pad, "key": "backspace" }))).contains("hello worl\""));
    press(pad, "menu item \"Edit\"");
    look(pad);
    say(act("app.key", json!({ "window": pad, "key": "escape" })));
    picture(pad);
    end_of_job();
    w.end();

    // GTK 4: a calculator.
    let w = user.watch("gnome-calculator");
    let calc = opened("Calculator");
    let seen = look(calc);
    for key in ["7", "×", "6", "="] {
        say(act("app.press", json!({ "window": calc, "n": nth(&seen, &format!("button \"{key}\"")) })));
    }
    assert!(look(calc).contains("42"));
    picture(calc);
    end_of_job();
    w.end();
}

// A window to save a file reaches every folder, so each step in it is asked.
#[test]
#[ignore]
fn save_windows_are_dialogs() {
    let user = User::new();
    let w = user.watch("save window");
    let pad = opened("Mousepad");
    let real = |window: i64, n: i64| {
        let mut args = json!({ "window": window, "n": n });
        facts("app.type", &mut args).unwrap();
        args
    };
    let text = nth(&look(pad), "document");
    assert_eq!(real(pad, text)["dialog"], false);
    say(act("app.type", json!({ "window": pad, "n": text, "text": "abc" })));
    // What is under a click is named by the program, not by the model.
    let (wide, _) = picture(pad);
    let names: Vec<String> = (0..wide.min(300)).step_by(10).filter_map(|x| {
        let mut args = json!({ "window": pad, "x": x, "y": 12, "what": "nothing" });
        facts("app.click", &mut args).ok()?;
        args["name"].as_str().map(String::from)
    }).collect();
    println!("{names:?}");
    assert!(names.iter().any(|n| n == "File") && names.iter().any(|n| n == "Edit"));
    press(pad, "menu item \"File\"");
    press(pad, "menu item \"Save As");
    std::thread::sleep(Duration::from_secs(1));
    let list = say(act("apps.list", json!({})));
    let save: i64 = list.lines().filter_map(|l| l.split(',').next()?.trim().parse().ok()).find(|&h: &i64| h != pad).expect("no save window");
    // GTK 3 shows nothing readable in here, so the mark is read with a key.
    let mut args = json!({ "window": save, "key": "enter" });
    facts("app.key", &mut args).unwrap();
    assert_eq!(args["dialog"], true);
    end_of_job();
    w.end();
}

#[test]
#[ignore]
fn password_boxes_stay_closed() {
    let user = User::new();
    let dir = user.home.join(".local/share/applications");
    std::fs::create_dir_all(&dir).unwrap();
    let script = user.home.join("ask.py");
    std::fs::write(&script, "from PyQt6.QtWidgets import QApplication, QLineEdit\na = QApplication([])\ne = QLineEdit()\ne.setEchoMode(QLineEdit.EchoMode.Password)\ne.setText('tiger')\ne.setWindowTitle('Ask Qt')\ne.show()\na.exec()\n").unwrap();
    for (name, exec) in [("Ask Four", "zenity --password".to_string()), ("Ask Qt", format!("python3 {}", script.display()))] {
        std::fs::write(dir.join(format!("{name}.desktop")), format!("[Desktop Entry]\nType=Application\nName={name}\nExec={exec}\n")).unwrap();
    }
    let w = user.watch("password boxes");
    for name in ["Ask Four", "Ask Qt"] {
        let ask = opened(name);
        let seen = look(ask);
        assert!(seen.contains("password field") && !seen.contains("tiger"), "{seen}");
        let n = nth(&seen, "password field");
        assert_eq!(act("app.type", json!({ "window": ask, "n": n, "text": "x" })).unwrap_err(), SECRET);
        assert_eq!(act("app.press", json!({ "window": ask, "n": n })).unwrap_err(), SECRET);
        // Nor by a picture: Qt's box fills its window.
        if name == "Ask Qt" {
            let (wide, high) = picture(ask);
            assert_eq!(act("app.click", json!({ "window": ask, "x": wide / 2, "y": high / 2 })).unwrap_err(), SECRET);
            assert_eq!(act("app.key", json!({ "window": ask, "key": "backspace" })).unwrap_err(), SECRET);
        }
        end_of_job();
    }
    w.end();
}

#[test]
#[ignore]
fn programs_that_are_refused() {
    let user = User::new();
    let w = user.watch("refused");
    let e = act("app.open", json!({ "app": "XTerm" })).unwrap_err();
    println!("XTerm: {e}");
    assert_eq!(e, "Terminals are closed to jobs.");
    assert!(host().helper.is_none());
    w.end();
    // Already running for the user, on their screen. The second name is longer than the 15 letters the kernel keeps.
    for (name, program) in [("Mousepad", "mousepad"), ("Calculator", "gnome-calculator")] {
        let mut mine = Command::new(program).stdout(Stdio::null()).stderr(Stdio::null()).env_remove("WAYLAND_DISPLAY").env_remove("DBUS_SESSION_BUS_ADDRESS").spawn().unwrap();
        std::thread::sleep(Duration::from_secs(2));
        let e = act("app.open", json!({ "app": name })).unwrap_err();
        let _ = mine.kill();
        let _ = mine.wait();
        println!("{name}: {e}");
        assert!(e.starts_with(&format!("The user has {name} open.")), "{e}");
    }
}

// A GTK 4 entry takes no text directly, so it is typed key by key.
#[test]
#[ignore]
fn typing_by_keys() {
    let user = User::new();
    let dir = user.home.join(".local/share/applications");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("ask.desktop"), "[Desktop Entry]\nType=Application\nName=Ask Text\nExec=zenity --entry --text=Name\n").unwrap();
    let w = user.watch("typing by keys");
    let ask = opened("Ask Text");
    let seen = look(ask);
    let n = nth(&seen, "field");
    assert!(say(act("app.type", json!({ "window": ask, "n": n, "text": "Ab c-1" }))).contains("reads \"Ab c-1\""));
    assert!(say(act("app.type", json!({ "window": ask, "n": n, "text": " ü€Ω", "add": true }))).contains("reads \"Ab c-1 ü€Ω\""));
    assert!(say(act("app.type", json!({ "window": ask, "n": n, "text": "new" }))).contains("reads \"new\""));
    let (wide, high) = picture(ask);
    say(act("app.click", json!({ "window": ask, "x": wide / 2, "y": high / 2 })));
    assert!(press(ask, "button \"OK\"").contains("The window closed."));
    end_of_job();
    w.end();
}

#[test]
#[ignore]
fn a_display_that_dies_is_replaced() {
    let user = User::new();
    let w = user.watch("dead display");
    opened("Mousepad");
    let helper = host().pid().unwrap();
    let xvfb = processes().find(|&p| below(p, helper) && program(p).as_deref() == Some("xvfb")).unwrap();
    unsafe { libc::kill(xvfb as i32, libc::SIGKILL) };
    std::thread::sleep(Duration::from_millis(500));
    assert!(say(act("apps.list", json!({}))).starts_with("no: Monk AI lost that program."));
    assert!(say(act("apps.list", json!({}))).starts_with("Jobs have no programs open yet."));
    assert_ne!(host().pid(), Some(helper));
    end_of_job();
    w.end();
}

// Not a test: plays Monk AI for the one below, until it is killed.
#[test]
#[ignore]
fn a_parent() {
    if std::env::var_os("MONK_TEST_PARENT").is_some() {
        opened("Mousepad");
        opened("FeatherPad");
        println!("READY");
        std::thread::sleep(Duration::from_secs(60));
    }
}

#[test]
#[ignore]
fn killing_monk_leaves_nothing() {
    let user = User::new();
    let mut parent = Command::new("/proc/self/exe").args(["--ignored", "--exact", "agent::linux::tests::a_parent", "--nocapture"]).env("MONK_TEST_PARENT", "1").stdout(Stdio::piped()).spawn().unwrap();
    let mut lines = BufReader::new(parent.stdout.take().unwrap()).lines().map_while(Result::ok);
    assert!(lines.any(|l| l.ends_with("READY")));
    let below_it: Vec<(u32, String)> = processes().filter(|&p| below(p, parent.id())).map(|p| (p, program(p).unwrap_or_default())).collect();
    println!("running: {below_it:?}");
    for want in ["xvfb", "dbus-daemon", "mousepad", "featherpad"] {
        assert!(below_it.iter().any(|p| p.1 == want), "{want}");
    }
    let dirs = || std::fs::read_dir(&user.home).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("monk-agent-")).count();
    assert_eq!(dirs(), 1);
    // kill -9
    parent.kill().unwrap();
    parent.wait().unwrap();
    std::thread::sleep(Duration::from_secs(3));
    let left: Vec<&(u32, String)> = below_it.iter().filter(|p| std::fs::read_to_string(format!("/proc/{}/stat", p.0)).is_ok_and(|s| !s.contains(") Z "))).collect();
    println!("left after kill -9: {left:?}, private folders: {}", dirs());
    assert!(left.is_empty() && dirs() == 0);
}
