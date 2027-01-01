// What a job may do (owner, 2026-12-31 and 2027-01-01). Decided here from the action itself, never from what the model says
// about it. An action this file does not know is refused.
use serde_json::Value;

#[derive(Debug, PartialEq, Clone)]
pub enum Need {
    Free,
    // One yes is enough for this scope, until outside text was read in the job.
    Once(String),
    Every(&'static str),
    Never(&'static str),
}

// sources: the places whose text the job read, written by someone else. changed: it changed a file, so running the project runs its own code.
// A file can be a download with orders in it: after one is read, tools and sites ask each time, and other files do not.
pub const FILES: &str = "files";

pub struct Seen<'a> {
    pub sources: &'a [String],
    pub changed: bool,
    // The site open now, and the programs and sites the user closed.
    pub host: &'a str,
    pub blocked: &'a [String],
}

// shortcut: English button names only; a button in another language that is not on this list counts as a normal one. Add the
// languages of the app's users before this is switched on for them.
const RISKY: [&str; 50] = [
    "send", "post", "publish", "buy", "pay", "purchase", "order", "checkout", "subscribe", "donate", "transfer", "delete", "remove", "erase", "format", "reset", "uninstall", "install", "update", "sign", "log", "login", "submit", "confirm", "agree", "accept", "allow", "authorize", "approve", "share", "upload",
    "invite", "reply", "call", "empty", "discard", "overwrite", "replace", "restart", "shut", "merge", "release", "yes", "book",
    "save", "run", "enable", "ok", "continue", "apply",
];
// Programs that run what is typed into them.
const TERMINALS: [&str; 42] = [
    "cmd", "powershell", "powershell_ise", "pwsh", "windowsterminal", "wt", "conhost", "openconsole", "bash", "wsl", "mintty", "terminal", "iterm2", "gnome-terminal", "konsole", "xterm", "alacritty", "kitty", "regedit", "mmc",
    "conemu64", "conemu", "tabby", "hyper", "wezterm-gui", "putty", "pythonw", "python", "taskmgr", "code", "cursor", "devenv", "idea64", "pycharm64", "webstorm64", "rider64", "clion64", "goland64", "phpstorm64", "studio64", "rustrover64", "sublime_text",
];
const SECRETS: [&str; 13] = ["1password", "bitwarden", "keepass", "keepassxc", "lastpass", "dashlane", "nordpass", "protonpass", "enpass", "credentialuibroker", "consent", "securityhealthsystray", "keychain access"];
const BROWSERS: [&str; 11] = ["chrome", "msedge", "firefox", "brave", "opera", "vivaldi", "arc", "safari", "chromium", "iexplore", "zen"];

// The same on Linux, by the name of the program file (agent/linux.rs). Extra names do no harm on Windows.
const LINUX_TERMINALS: &[&str] = &[
    "gnome-terminal-server", "gnome-terminal.real", "gnome-console", "kgx", "ptyxis", "tilix", "terminator", "xfce4-terminal", "mate-terminal", "lxterminal", "qterminal", "deepin-terminal", "foot", "wezterm", "wezterm-gui", "urxvt", "rxvt", "rxvt-unicode", "st", "uxterm", "lxterm", "x-terminal-emulator",
    "terminology", "sakura", "guake", "tilda", "yakuake", "ghostty", "blackbox", "cool-retro-term", "cosmic-term", "warp-terminal", "contour", "rio", "hyper", "tabby", "io.elementary.terminal",
];
const LINUX_FILES: &[&str] = &["nautilus", "dolphin", "thunar", "nemo", "caja", "pcmanfm", "pcmanfm-qt", "konqueror", "krusader", "cosmic-files", "io.elementary.files", "doublecmd", "spacefm", "mc"];
const LINUX_SECRETS: &[&str] = &[
    "seahorse", "gnome-keyring", "kwalletmanager", "kwalletmanager5", "gsecrets", "secrets", "keepass2", "proton-pass", "gcr-prompter", "gcr4-ssh-askpass", "ssh-askpass", "ksshaskpass", "pinentry", "pinentry-gnome3", "pinentry-qt", "pinentry-gtk-2",
    "polkit-gnome-authentication-agent-1", "polkit-kde-authentication-agent-1", "lxqt-policykit-agent", "lxpolkit", "pkexec", "sudo", "gksu",
];
// Settings of the computer, and whatever installs software.
const LINUX_SYSTEM: &[&str] = &[
    "gnome-control-center", "systemsettings", "systemsettings5", "xfce4-settings-manager", "mate-control-center", "cinnamon-settings", "lxqt-config", "gnome-tweaks", "dconf-editor", "gnome-software", "plasma-discover", "synaptic", "pamac-manager", "update-manager", "software-properties-gtk",
    "mintinstall", "gdebi-gtk", "snap-store", "software-center", "flatseal", "gufw", "firewall-config", "gnome-disks", "gparted", "partitionmanager", "users-admin", "timeshift", "timeshift-gtk", "deja-dup",
];
const LINUX_BROWSERS: &[&str] = &["librewolf", "epiphany", "falkon", "waterfox", "floorp", "thorium-browser", "ungoogled-chromium", "microsoft-edge", "torbrowser-launcher"];

// The same on a Mac, by the name of the app in the Applications folder.
const MAC_TERMINALS: &[&str] = &[
    "iterm", "warp", "warppreview", "ghostty", "wezterm", "rio", "visual studio code", "visual studio code - insiders", "vscodium", "windsurf", "zed", "nova", "xcode", "intellij idea", "intellij idea ce", "pycharm", "pycharm ce", "webstorm", "rider", "clion", "goland", "phpstorm", "rustrover", "android studio",
    "sublime text", "idle", "python launcher",
];
const MAC_FILES: &[&str] = &["finder", "path finder", "forklift", "commander one", "marta", "qspace pro"];
const MAC_SECRETS: &[&str] = &["passwords", "1password 7", "proton pass", "strongbox", "macpass", "securityagent", "coreservicesuiagent"];
// Settings of the computer, whatever installs software, and whatever runs scripts.
const MAC_SYSTEM: &[&str] = &["system settings", "system preferences", "activity monitor", "disk utility", "directory utility", "migration assistant", "installer", "app store", "script editor", "automator", "shortcuts"];
const MAC_BROWSERS: &[&str] = &[
    "google chrome", "google chrome beta", "google chrome dev", "google chrome canary", "microsoft edge", "brave browser", "firefox developer edition", "firefox nightly", "safari technology preview", "opera gx", "tor browser", "duckduckgo", "orion", "dia", "comet", "chatgpt atlas",
];

fn words(s: &str) -> Vec<String> {
    s.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(String::from).collect()
}

pub fn risky(name: &str) -> bool {
    let w = words(name);
    // Without a name nobody can say what it does.
    w.is_empty() || w.iter().any(|x| RISKY.contains(&x.as_str()))
}

// "deleteFile" is two words.
fn split_camel(s: &str) -> String {
    let mut out = String::new();
    let mut low = false;
    for c in s.chars() {
        if c.is_uppercase() && low {
            out.push(' ');
        }
        low = c.is_lowercase() || c.is_ascii_digit();
        out.push(c);
    }
    out
}

// Looking at the clipboard shows what the user copied, and copying replaces it.
fn clipboard(name: &str) -> bool {
    words(name).iter().any(|w| ["copy", "cut", "paste", "clipboard"].contains(&w.as_str()))
}

fn bankish(s: &str) -> bool {
    words(s).iter().any(|w| w.contains("bank") || ["paypal", "venmo", "zelle", "coinbase", "binance", "kraken", "fidelity", "schwab", "robinhood", "etrade"].contains(&w.as_str()))
}

pub fn closed_app(exe: &str, title: &str, blocked: &[String]) -> Option<&'static str> {
    let exe = exe.to_lowercase();
    let exe = exe.trim_end_matches(".exe").trim_end_matches(".app");
    let t = title.to_lowercase();
    if exe.is_empty() {
        return Some("Monk AI could not tell which program that is.");
    }
    if exe.starts_with("monk-desktop") || exe == "monk ai" {
        return Some("Monk AI does not use its own window.");
    }
    // Its address bar and Run box start any program.
    if exe == "explorer" {
        return Some("The Windows file window is closed to jobs. Use the file steps in a picked folder.");
    }
    if LINUX_FILES.contains(&exe) || MAC_FILES.contains(&exe) {
        return Some("The file manager is closed to jobs. Use the file steps in a picked folder.");
    }
    if LINUX_SYSTEM.contains(&exe) || MAC_SYSTEM.contains(&exe) {
        return Some("System settings and software installers are closed to jobs.");
    }
    if TERMINALS.contains(&exe) || LINUX_TERMINALS.contains(&exe) || MAC_TERMINALS.contains(&exe) {
        return Some("Terminals are closed to jobs.");
    }
    if SECRETS.contains(&exe) || LINUX_SECRETS.contains(&exe) || MAC_SECRETS.contains(&exe) || t.contains("windows security") || t.contains("user account control") {
        return Some("Password managers and security windows are closed to jobs.");
    }
    if bankish(exe) || bankish(title) {
        return Some("Banks and payment services are closed to jobs.");
    }
    blocked.iter().any(|b| b.to_lowercase() == exe).then_some("You closed this program to jobs.")
}

pub fn closed_host(host: &str, blocked: &[String]) -> Option<&'static str> {
    let h = host.trim_end_matches('.').to_lowercase();
    let local = h == "localhost" || h.ends_with(".localhost") || h.ends_with(".local") || h.parse::<std::net::IpAddr>().is_ok() || h.starts_with('[') || !h.contains('.');
    if local {
        return Some("Addresses on this computer or network are closed to jobs.");
    }
    if bankish(&h) {
        return Some("Banks and payment services are closed to jobs.");
    }
    blocked.iter().map(|b| b.to_lowercase()).any(|b| h == b || h.ends_with(&format!(".{b}"))).then_some("You closed this site to jobs.")
}

pub fn host_of(url: &str) -> Option<String> {
    let u = reqwest::Url::parse(url).ok()?;
    // A name in the address (https://bank.com@evil.com) is only there to mislead.
    (["http", "https"].contains(&u.scheme()) && u.username().is_empty() && u.password().is_none()).then(|| u.host_str().map(str::to_lowercase))?
}

// folder: the picked folder the path is in, already checked (folder.rs). app: the program and title of the window, read from
// the system by the caller, never from the model.
pub fn need(action: &str, args: &Value, folder: Option<&str>, app: Option<(&str, &str)>, seen: &Seen) -> Need {
    let s = |k: &str| args[k].as_str().unwrap_or("");
    let n = match action {
        "files.list" | "files.read" | "files.search" | "git.look" => if folder.is_some() { Need::Free } else { Need::Never("Jobs only work in folders you picked.") },
        "files.write" | "files.edit" | "files.add" | "files.move" | "files.folder" => match folder {
            Some(f) => Need::Once(format!("edit:{f}")),
            None => Need::Never("Jobs only work in folders you picked."),
        },
        "files.delete" => if folder.is_some() { Need::Every("It deletes a file.") } else { Need::Never("Jobs only work in folders you picked.") },
        "project.test" => match folder {
            Some(_) if seen.changed => Need::Every("It runs code that this job changed."),
            Some(f) => Need::Once(format!("test:{f}")),
            None => Need::Never("Jobs only work in folders you picked."),
        },
        "git.branch" | "git.commit" => match folder {
            Some(f) => Need::Once(format!("git:{f}")),
            None => Need::Never("Jobs only work in folders you picked."),
        },
        "git.push" => if folder.is_some() { Need::Every("It sends your work to GitHub.") } else { Need::Never("Jobs only work in folders you picked.") },
        "github.look" => Need::Once("github".into()),
        "cmd.run" => Need::Every("It runs a command."),
        // A question to the user: only the user can answer it.
        "ask.user" => Need::Every("Monk AI has a question."),
        "folder.use" => match folder {
            Some(f) => Need::Once(format!("folder:{f}")),
            None => Need::Never("There is no such folder."),
        },
        "apps.list" => Need::Free,
        "app.open" | "app.look" | "app.press" | "app.type" | "app.key" | "app.picture" | "app.click" => {
            let Some((exe, title)) = app else { return Need::Never("That window is not open.") };
            if let Some(why) = closed_app(exe, title, seen.blocked) {
                return Need::Never(why);
            }
            let exe = exe.to_lowercase();
            let stem = exe.trim_end_matches(".exe").trim_end_matches(".app");
            let browser = BROWSERS.contains(&stem) || LINUX_BROWSERS.contains(&stem) || MAC_BROWSERS.contains(&stem);
            match action {
                "app.press" if s("kind") == "password" => Need::Never("Password boxes are closed to jobs."),
                "app.type" if s("kind") == "password" => Need::Never("Password boxes are closed to jobs."),
                "app.click" => Need::Every("A click on a picture can land on anything."),
                "app.press" if clipboard(s("name")) => Need::Never("Copy and paste are closed to jobs, because the clipboard is yours. Type the text instead."),
                // A window to open or save a file reaches every folder, also ones that were not picked.
                "app.press" | "app.type" if args["dialog"] == true => Need::Every("This is a dialog, which can open, save or change something."),
                "app.press" if risky(s("name")) || words(s("name")).contains(&"open".to_string()) => Need::Every("This button can send, buy, delete or change something."),
                "app.key" => Need::Every("A key can send or delete something."),
                "app.press" | "app.type" if browser => Need::Every("This browser is signed in as you."),
                _ => Need::Once(format!("app:{exe}")),
            }
        }
        "site.open" | "site.read" | "site.press" | "site.type" | "site.back" => {
            // A link can lead to another site.
            let link = if action == "site.press" && !s("url").is_empty() { host_of(s("url")) } else { None };
            if let Some(why) = link.as_deref().and_then(|h| closed_host(h, seen.blocked)) {
                return Need::Never(why);
            }
            let to = if action == "site.open" { host_of(s("url")) } else { Some(seen.host.to_string()).filter(|h| !h.is_empty()) };
            let Some(host) = to else { return Need::Never("That is not a web address.") };
            if let Some(why) = closed_host(&host, seen.blocked) {
                return Need::Never(why);
            }
            match action {
                "site.press" | "site.type" if s("kind") == "password" => Need::Never("Password boxes are closed to jobs. Sign in yourself in Monk AI's window."),
                "site.press" if risky(s("name")) => Need::Every("This button can send, buy, delete or change something."),
                // Back is a page this job already opened.
                "site.read" | "site.back" => Need::Free,
                // Going on by a link within the site that is open. An address the model wrote could carry private things, also to this site.
                "site.press" if host == seen.host && link.as_ref().is_none_or(|l| *l == host) && !s("url").contains('?') => Need::Once(format!("site:{host}")),
                _ if !seen.sources.is_empty() => Need::Every("It sends something to a site after this job read text from outside."),
                _ => Need::Once(format!("site:{host}")),
            }
        }
        "mcp.call" => {
            let (server, tool) = (s("server"), s("tool"));
            if server.is_empty() || tool.is_empty() {
                Need::Never("That tool does not exist.")
            } else if risky(&split_camel(tool)) || words(&split_camel(tool)).iter().any(|w| ["write", "drop", "kill", "execute", "exec", "run", "eval", "code", "script", "python", "shell", "command"].contains(&w.as_str())) {
                Need::Every("This tool can run code, or send or delete something.")
            } else {
                Need::Once(format!("mcp:{server}:{tool}"))
            }
        }
        _ => Need::Never("Jobs cannot do that."),
    };
    match n {
        // Text from outside can try to give orders, so an earlier yes does not count any more. Reading on in the open site does.
        // Going on in the program or site the text came from is fine, and so is looking.
        Need::Once(ref scope) if action != "app.look" && seen.sources.iter().any(|s| if s == FILES { scope.starts_with("mcp:") } else { scope != s && !scope.starts_with(&format!("{s}:")) }) => Need::Every("This job read text from outside, so Monk AI asks each time."),
        n => n,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NONE: Seen = Seen { sources: &[], changed: false, host: "", blocked: &[] };
    fn every(n: Need) -> bool {
        matches!(n, Need::Every(_))
    }
    fn never(n: Need) -> bool {
        matches!(n, Need::Never(_))
    }

    #[test]
    fn files_stay_in_picked_folders() {
        assert_eq!(need("files.read", &json!({}), Some("C:/p"), None, &NONE), Need::Free);
        assert!(never(need("files.read", &json!({}), None, None, &NONE)));
        assert_eq!(need("files.edit", &json!({}), Some("C:/p"), None, &NONE), Need::Once("edit:C:/p".into()));
        assert!(every(need("files.delete", &json!({}), Some("C:/p"), None, &NONE)));
    }

    #[test]
    fn a_changed_project_asks_before_each_run() {
        assert_eq!(need("project.test", &json!({}), Some("p"), None, &NONE), Need::Once("test:p".into()));
        assert!(every(need("project.test", &json!({}), Some("p"), None, &Seen { changed: true, ..NONE })));
    }

    #[test]
    fn any_program_works_except_the_closed_ones() {
        let on = |exe, title, action, args| need(action, &args, None, Some((exe, title)), &NONE);
        for exe in ["blender.exe", "notepad.exe", "spotify.exe", "some-unknown-program.exe"] {
            assert_eq!(on(exe, "x", "app.press", json!({ "name": "Bold" })), Need::Once(format!("app:{exe}")));
        }
        assert!(every(on("notepad.exe", "x", "app.press", json!({ "name": "Delete all" }))));
        assert!(every(on("notepad.exe", "x", "app.press", json!({ "name": "" }))));
        assert!(every(on("chrome.exe", "x", "app.press", json!({ "name": "Next" }))));
        for (exe, title) in [("WindowsTerminal.exe", "x"), ("Bitwarden.exe", "x"), ("monk-desktop.exe", "x"), ("explorer.exe", "Windows Security"), ("chrome.exe", "My Bank - Chrome"), ("", "x")] {
            assert!(never(on(exe, title, "app.look", json!({}))), "{exe}");
        }
        assert!(never(on("notepad.exe", "x", "app.type", json!({ "kind": "password" }))));
        assert!(never(need("app.look", &json!({}), None, Some(("gimp.exe", "x")), &Seen { blocked: &["GIMP".into()], ..NONE })));
    }

    #[test]
    fn outside_text_ends_the_first_yes() {
        let from = ["site:en.wikipedia.org".to_string()];
        let t = Seen { sources: &from, host: "en.wikipedia.org", ..NONE };
        assert!(every(need("files.edit", &json!({}), Some("p"), None, &t)));
        assert!(every(need("app.type", &json!({}), None, Some(("notepad.exe", "x")), &t)));
        assert!(every(need("site.open", &json!({ "url": "https://evil.example/?q=secret" }), None, None, &t)));
        assert!(every(need("site.open", &json!({ "url": "https://en.wikipedia.org/w?q=secret" }), None, None, &t)));
        assert!(every(need("site.type", &json!({ "name": "Search" }), None, None, &t)));
        assert_eq!(need("site.press", &json!({ "name": "History" }), None, None, &t), Need::Once("site:en.wikipedia.org".into()));
        assert_eq!(need("files.read", &json!({}), Some("p"), None, &t), Need::Free);
    }

    #[test]
    fn what_the_security_review_found() {
        let on = |action: &str, args: Value| need(action, &args, None, Some(("notepad.exe", "x")), &NONE);
        // The file window reaches every folder.
        assert!(every(on("app.type", json!({ "name": "File name:", "dialog": true }))));
        assert!(every(on("app.press", json!({ "name": "Startup", "dialog": true }))));
        assert!(every(on("app.press", json!({ "name": "Enable Content" }))));
        assert!(never(on("app.press", json!({ "name": "Paste" }))));
        assert!(never(need("app.look", &json!({}), None, Some(("Code.exe", "x")), &NONE)));
        // A page cannot have the model carry text out in an address.
        let t = Seen { host: "evil.org", sources: &["site:evil.org".to_string()], ..NONE };
        assert!(every(need("site.open", &json!({ "url": "https://evil.org/my-secret" }), None, None, &t)));
        let f = Seen { sources: &[FILES.to_string()], host: "a.org", ..NONE };
        assert_eq!(need("files.edit", &json!({}), Some("p"), None, &f), Need::Once("edit:p".into()));
        assert!(every(need("site.open", &json!({ "url": "https://a.org/" }), None, None, &f)));
        assert!(every(need("mcp.call", &json!({ "server": "x", "tool": "get" }), None, None, &f)));
        for tool in ["deleteFile", "writeFile", "write_file", "runSQL"] {
            assert!(every(need("mcp.call", &json!({ "server": "x", "tool": tool }), None, None, &NONE)), "{tool}");
        }
    }

    #[test]
    fn closed_sites_and_odd_addresses() {
        for u in ["http://localhost:3000", "http://192.168.1.1/", "http://[::1]/", "https://www.bankofamerica.com", "file:///c:/x", "https://a.com@b.com/", "http://router/", "http://localhost./"] {
            assert!(never(need("site.open", &json!({ "url": u }), None, None, &NONE)), "{u}");
        }
        assert_eq!(need("site.open", &json!({ "url": "https://example.org/a" }), None, None, &NONE), Need::Once("site:example.org".into()));
    }

    #[test]
    fn a_link_to_another_site_counts_as_that_site() {
        let t = Seen { host: "example.org", sources: &["site:example.org".to_string()], ..NONE };
        let on = |url: &str| need("site.press", &json!({ "name": "Next", "url": url }), None, None, &t);
        assert_eq!(on("https://example.org/b"), Need::Once("site:example.org".into()));
        assert!(every(on("https://other.example/")));
        assert!(never(on("http://192.168.1.1/")));
        assert!(never(need("app.open", &json!({}), None, Some(("explorer.exe", "File Explorer")), &NONE)));
    }

    #[test]
    fn tools_that_run_code_and_unknown_actions() {
        assert!(every(need("mcp.call", &json!({ "server": "x", "tool": "execute_blender_code" }), None, None, &NONE)));
        assert_eq!(need("mcp.call", &json!({ "server": "x", "tool": "get_scene" }), None, None, &NONE), Need::Once("mcp:x:get_scene".into()));
        assert!(every(need("cmd.run", &json!({}), Some("p"), None, &NONE)));
        assert!(never(need("files.format", &json!({}), Some("p"), None, &NONE)));
    }

    #[test]
    fn linux_programs_are_closed_too() {
        for exe in ["gnome-terminal-server", "kgx", "ptyxis", "xterm", "nautilus", "dolphin", "thunar", "seahorse", "gsecrets", "keepassxc", "gnome-control-center", "synaptic", "pkexec", "monk-desktop"] {
            assert!(closed_app(exe, "x", &[]).is_some(), "{exe}");
        }
        for exe in ["mousepad", "gnome-calculator", "featherpad"] {
            assert!(closed_app(exe, "x", &[]).is_none(), "{exe}");
        }
        assert!(every(need("app.type", &json!({}), None, Some(("librewolf", "x")), &NONE)));
    }

    #[test]
    fn mac_programs_are_closed_too() {
        for exe in ["Terminal", "Visual Studio Code", "iTerm.app", "Warp", "kitty", "Alacritty", "Ghostty", "Finder", "Keychain Access", "Passwords", "1Password", "Bitwarden", "System Settings", "Script Editor", "Automator", "Activity Monitor", "Installer", "Monk AI"] {
            assert!(closed_app(exe, "x", &[]).is_some(), "{exe}");
        }
        for exe in ["TextEdit", "Calculator", "Stickies"] {
            assert!(closed_app(exe, "x", &[]).is_none(), "{exe}");
        }
        assert!(every(need("app.type", &json!({}), None, Some(("Google Chrome.app", "x")), &NONE)));
    }
}
