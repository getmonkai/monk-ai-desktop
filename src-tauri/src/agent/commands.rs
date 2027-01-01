// Git, GitHub, a project own tests, and single commands. Programs are started directly, never through a shell.
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::{Did, folder};

const SHOWN: usize = 8_000;
const TEST_TIME: Duration = Duration::from_secs(600);
const CMD_TIME: Duration = Duration::from_secs(120);
const GIT_TIME: Duration = Duration::from_secs(120);

// A program and everything it starts, so all of it can be ended at once.
#[cfg(windows)]
mod tree {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;

    // Declared here: a job object needs no crate, and taskkill loses the children once their parent has ended.
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(security: *const c_void, name: *const u16) -> *mut c_void;
        fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
        fn TerminateJobObject(job: *mut c_void, code: u32) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }
    pub struct Tree(usize);
    impl Tree {
        pub fn of(child: &std::process::Child) -> Tree {
            let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            unsafe { AssignProcessToJobObject(job, child.as_raw_handle()) };
            Tree(job as usize)
        }
        pub fn kill(&self) {
            unsafe { TerminateJobObject(self.0 as *mut c_void, 1) };
        }
    }
    impl Drop for Tree {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0 as *mut c_void) };
        }
    }
}
#[cfg(unix)]
mod tree {
    unsafe extern "C" {
        fn kill(pid: i32, signal: i32) -> i32;
    }
    pub struct Tree(i32);
    impl Tree {
        pub fn of(child: &std::process::Child) -> Tree {
            Tree(child.id() as i32)
        }
        // The program was started as the leader of its own group (see quiet).
        pub fn kill(&self) {
            unsafe { kill(-self.0, 9) };
        }
    }
}
pub(super) use tree::Tree;

// No window, its own group, and Windows must not pick a program up from the folder it runs in.
pub(super) fn quiet(c: &mut Command) {
    c.env("NoDefaultCurrentDirectoryInExePath", "1");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        c.process_group(0);
    }
}

// Windows adds only .exe by itself, and npm and npx are .cmd files. A bare name is looked for on PATH only, never in the
// folder; a name with a slash is meant from the folder.
pub(super) fn find(name: &str, base: &Path) -> Option<PathBuf> {
    let exts: &[&str] = if cfg!(windows) { &[".exe", ".com", ".cmd", ".bat"] } else { &[] };
    let bare = !name.contains('/') && !name.contains('\\');
    let dirs: Vec<PathBuf> = if bare {
        std::env::var_os("PATH").map(|p| std::env::split_paths(&p).filter(|d| d.is_absolute()).collect()).unwrap_or_default()
    } else {
        vec![base.to_path_buf()]
    };
    dirs.iter().find_map(|d| {
        let p = d.join(name);
        if (!cfg!(windows) || p.extension().is_some()) && p.is_file() {
            return Some(p);
        }
        exts.iter().map(|e| d.join(format!("{name}{e}"))).find(|p| p.is_file())
    })
}

// cmd.exe cannot start in a \\?\ folder, which is what canonicalize() gives on Windows.
fn plain(p: &Path) -> PathBuf {
    match p.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        Some(s) if s.get(1..2) == Some(":") => s.into(),
        _ => p.into(),
    }
}

struct Ran {
    code: Option<i32>,
    out: String,
    // Both outputs, in the order they came.
    all: String,
    // Set when it was ended before it was done.
    cut_off: Option<String>,
}

impl Ran {
    fn ok(&self) -> bool {
        self.cut_off.is_none() && self.code == Some(0)
    }
    fn exit(&self) -> String {
        self.code.map_or("unknown".into(), |c| c.to_string())
    }
}

fn keep(to: &Mutex<Vec<u8>>, bytes: &[u8], max: usize) {
    let mut b = to.lock().unwrap_or_else(|e| e.into_inner());
    b.extend_from_slice(bytes);
    if b.len() > max * 2 {
        let over = b.len() - max;
        b.drain(..over);
    }
}

fn text(from: &Mutex<Vec<u8>>) -> String {
    String::from_utf8_lossy(&from.lock().unwrap_or_else(|e| e.into_inner())).into_owned()
}

fn run(mut c: Command, time: Duration, stop: &dyn Fn() -> bool) -> Result<Ran, String> {
    quiet(&mut c);
    let mut child: Child = c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|_| "The computer could not start that program.".to_string())?;
    let tree = Tree::of(&child);
    let (out, all) = (Arc::new(Mutex::new(vec![])), Arc::new(Mutex::new(vec![])));
    let (done, ended) = mpsc::channel();
    let pipes: [(Option<Box<dyn Read + Send>>, bool); 2] = [(child.stdout.take().map(|p| Box::new(p) as _), true), (child.stderr.take().map(|p| Box::new(p) as _), false)];
    for (pipe, is_out) in pipes {
        let (out, all, done) = (out.clone(), all.clone(), done.clone());
        std::thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            if let Some(mut pipe) = pipe {
                while let Ok(n @ 1..) = pipe.read(&mut chunk) {
                    if is_out {
                        keep(&out, &chunk[..n], 4 * 1024 * 1024);
                    }
                    keep(&all, &chunk[..n], SHOWN * 4);
                }
            }
            done.send(()).ok();
        });
    }
    let end = Instant::now() + time;
    let (code, cut_off) = loop {
        match child.try_wait() {
            Ok(Some(s)) => break (s.code(), None),
            _ if stop() => break (None, Some("Stopped.".to_string())),
            _ if Instant::now() >= end => break (None, Some(format!("Stopped after {} s.", time.as_secs()))),
            _ => std::thread::sleep(Duration::from_millis(30)),
        }
    };
    if cut_off.is_some() {
        tree.kill();
        child.kill().ok();
        child.wait().ok();
    }
    // Never a plain join: something the program left running can hold a pipe open for ever.
    for _ in 0..2 {
        if ended.recv_timeout(Duration::from_secs(1)).is_err() {
            tree.kill();
            ended.recv_timeout(Duration::from_secs(1)).ok();
        }
    }
    Ok(Ran { code, out: text(&out), all: text(&all), cut_off })
}

fn tail(s: &str) -> String {
    let s = s.trim_end();
    match s.chars().count().checked_sub(SHOWN) {
        Some(over @ 1..) => format!("[Earlier output cut.]\n{}", s.chars().skip(over).collect::<String>()),
        _ => s.into(),
    }
}

fn did(text: String) -> Result<Did, String> {
    Ok(Did { text, ..Default::default() })
}

// A list from the model: a real array, or the same written as text.
fn list(v: &Value) -> Result<Vec<String>, String> {
    let bad = || "Give the list as a JSON array of texts.".to_string();
    let parsed;
    let v = match v.as_str() {
        Some(s) if s.trim().is_empty() => return Ok(vec![]),
        Some(s) => {
            parsed = serde_json::from_str::<Value>(s).map_err(|_| bad())?;
            &parsed
        }
        None => v,
    };
    match v {
        Value::Null => Ok(vec![]),
        Value::Array(a) => a
            .iter()
            .map(|x| match x {
                Value::String(s) => Ok(s.clone()),
                Value::Number(_) | Value::Bool(_) => Ok(x.to_string()),
                _ => Err(bad()),
            })
            .collect(),
        _ => Err(bad()),
    }
}

struct Repo {
    git: PathBuf,
    top: PathBuf,
    // The picked folder, seen from the top: "." or a folder inside the project.
    within: String,
    // Settings in the project's own config that name a program for Git to run.
    programs: Vec<String>,
}

impl Repo {
    fn open(dir: &Path, stop: &dyn Fn() -> bool) -> Result<Repo, String> {
        let git = find("git", dir).ok_or("Git is not installed on this computer.")?;
        let mut r = Repo { git, top: plain(dir), within: ".".into(), programs: vec![] };
        let no = "That folder is not a Git project.";
        let top = r.git(&["rev-parse", "--show-toplevel"], stop)?;
        if !top.ok() {
            return Err(no.into());
        }
        let top = Path::new(top.out.trim_end()).canonicalize().map_err(|_| no)?;
        // A project's own settings can point Git at files somewhere else.
        let within = dir.canonicalize().ok().and_then(|d| d.strip_prefix(&top).ok().map(|p| p.to_string_lossy().replace('\\', "/"))).ok_or(no)?;
        r.top = plain(&top);
        if !within.is_empty() {
            r.within = within;
        }
        let set = r.git(&["config", "--includes", "--show-scope", "--list", "--name-only", "-z"], stop)?;
        if !set.ok() {
            return Err("Git is too old on this computer. Update it.".into());
        }
        let mut parts = set.out.split('\0');
        while let (Some(scope), Some(key)) = (parts.next(), parts.next()) {
            let k = key.to_lowercase();
            let runs = k.starts_with("filter.")
                || (k.starts_with("gpg.") && (k.ends_with("program") || k.ends_with("command")))
                || (k.starts_with("credential.") && k.ends_with("helper"))
                || ["core.sshcommand", "core.askpass", "core.gitproxy"].contains(&k.as_str())
                || (k.starts_with("remote.") && [".receivepack", ".uploadpack", ".vcs"].iter().any(|e| k.ends_with(e)));
            if runs && (scope == "local" || scope == "worktree") {
                r.programs.push(key.into());
            }
        }
        Ok(r)
    }

    fn command(&self) -> Command {
        let mut c = Command::new(&self.git);
        c.current_dir(&self.top);
        let no_hooks = if cfg!(windows) { "core.hooksPath=NUL" } else { "core.hooksPath=/dev/null" };
        for set in ["core.fsmonitor=false", no_hooks, "protocol.ext.allow=never", "gc.auto=0", "maintenance.auto=false", "log.showSignature=false", "core.quotePath=false"] {
            c.args(["-c", set]);
        }
        c.arg("--no-pager");
        for k in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_EXTERNAL_DIFF"] {
            c.env_remove(k);
        }
        c.envs([("GIT_TERMINAL_PROMPT", "0"), ("GIT_OPTIONAL_LOCKS", "0"), ("GIT_LITERAL_PATHSPECS", "1"), ("GIT_NO_LAZY_FETCH", "1")]);
        // The project's filter programs are switched off. As variables, because -c splits a name that holds "=".
        let filters: std::collections::BTreeSet<&str> = self.programs.iter().filter(|k| k.to_lowercase().starts_with("filter.")).filter_map(|k| k.rsplit_once('.').map(|x| x.0)).collect();
        let off: Vec<(String, &str)> = filters.iter().flat_map(|f| [("clean", ""), ("smudge", ""), ("process", ""), ("required", "false")].map(|(k, v)| (format!("{f}.{k}"), v))).collect();
        c.env("GIT_CONFIG_COUNT", off.len().to_string());
        for (i, (k, v)) in off.iter().enumerate() {
            c.env(format!("GIT_CONFIG_KEY_{i}"), k).env(format!("GIT_CONFIG_VALUE_{i}"), v);
        }
        c
    }

    fn git(&self, args: &[&str], stop: &dyn Fn() -> bool) -> Result<Ran, String> {
        let mut c = self.command();
        c.args(args);
        let r = run(c, GIT_TIME, stop)?;
        match &r.cut_off {
            Some(why) => Err(why.clone()),
            None => Ok(r),
        }
    }

    // Anything that writes or sends is not done at all in a project whose own settings would run a program.
    fn safe_to_write(&self) -> Result<(), String> {
        match self.programs.first() {
            Some(k) => Err(format!("This project's own Git settings run a program ({k}), so Monk AI leaves this to you.")),
            None => Ok(()),
        }
    }

    // What differs from the last commit: (two status letters, path from the top). Private files are left out.
    fn changes(&self, stop: &dyn Fn() -> bool) -> Result<Vec<(String, String)>, String> {
        let r = self.git(&["status", "--porcelain=v1", "-z", "--no-renames", "--untracked-files=all", "--ignore-submodules=all", "--", &self.within], stop)?;
        if !r.ok() {
            return Err(format!("Git could not read the project.\n{}", tail(&r.all)));
        }
        Ok(r.out
            .split('\0')
            .filter_map(|e| Some((e.get(..2)?.to_string(), e.get(3..)?.to_string())))
            // A folder here is another project inside this one.
            .filter(|(_, p)| !p.is_empty() && !p.ends_with('/') && !folder::private(Path::new(p)))
            .collect())
    }

    // A name from the model, as a path from the top.
    fn name(&self, dir: &Path, file: &str) -> Result<String, String> {
        if file.starts_with('-') {
            return Err(format!("\"{file}\" is not a file name."));
        }
        let (real, _) = folder::place(&[dir.to_path_buf()], file)?;
        let top = self.top.canonicalize().map_err(|_| "That folder is gone.")?;
        real.strip_prefix(&top).map(|p| p.to_string_lossy().replace('\\', "/")).map_err(|_| format!("\"{file}\" is not in this project."))
    }

    fn branch_now(&self, stop: &dyn Fn() -> bool) -> Result<String, String> {
        let r = self.git(&["symbolic-ref", "--quiet", "--short", "HEAD"], stop)?;
        if !r.ok() {
            return Err("The project is not on a branch. Make a branch first.".into());
        }
        Ok(r.out.trim().into())
    }
}

// Paths as many as fit on one command line.
fn fit<'a>(paths: &[&'a str]) -> Vec<&'a str> {
    let mut used = 0;
    paths
        .iter()
        .copied()
        .take_while(|p| {
            used += p.len() + 3;
            used < 20_000
        })
        .collect()
}

fn under(path: &str, base: &str) -> bool {
    base.is_empty() || path == base || path.starts_with(&format!("{base}/"))
}

fn look(r: &Repo, dir: &Path, what: &str, file: &str, stop: &dyn Fn() -> bool) -> Result<Did, String> {
    // "." at the top of the project comes out empty, which means everything.
    let file = if file.is_empty() { None } else { Some(r.name(dir, file)?).filter(|f| !f.is_empty()) };
    let wanted = |p: &str| file.as_deref().is_none_or(|f| under(p, f));
    match what {
        "status" => {
            let branch = r.branch_now(stop).unwrap_or_else(|_| "none".into());
            let all: Vec<String> = r.changes(stop)?.into_iter().filter(|(_, p)| wanted(p)).map(|(s, p)| format!("{s} {p}")).collect();
            did(format!("On branch {branch}.\n{}", if all.is_empty() { "Nothing has changed.".into() } else { tail(&all.join("\n")) }))
        }
        "diff" => {
            let changes = r.changes(stop)?;
            let (new, old): (Vec<_>, Vec<_>) = changes.iter().filter(|(_, p)| wanted(p)).partition(|(s, _)| s == "??");
            let old: Vec<&str> = old.iter().map(|(_, p)| p.as_str()).collect();
            let mut text = String::new();
            if !old.is_empty() {
                let since = if r.git(&["rev-parse", "--verify", "--quiet", "HEAD"], stop)?.ok() { "HEAD" } else { "--cached" };
                let mut args = vec!["diff", "--no-ext-diff", "--no-textconv", "--no-renames", "--ignore-submodules=all", since, "--"];
                let some = fit(&old);
                args.extend(&some);
                text = r.git(&args, stop)?.out;
                if some.len() < old.len() {
                    text.push_str("\n[Too many files to show all. Name one file.]");
                }
            }
            if !new.is_empty() {
                text.push_str(&format!("\nNew files (read them to see inside):\n{}", new.iter().map(|(_, p)| p.as_str()).collect::<Vec<_>>().join("\n")));
            }
            did(if text.trim().is_empty() { "Nothing has changed.".into() } else { tail(&text) })
        }
        "log" => {
            let path = file.as_deref().unwrap_or(&r.within);
            let l = r.git(&["log", "-n", "30", "--no-show-signature", "--no-ext-diff", "--no-textconv", "--date=short", "--format=%h %ad %an: %s", "--", path], stop)?;
            did(if l.ok() && !l.out.trim().is_empty() { tail(&l.out) } else { "There are no commits yet.".into() })
        }
        "branches" => {
            let l = r.git(&["branch", "--no-color", "--list"], stop)?;
            did(if l.out.trim().is_empty() { "There are no branches yet.".into() } else { tail(&l.out) })
        }
        _ => Err("Say what to look at: status, diff, log or branches.".into()),
    }
}

fn branch(r: &Repo, name: &str, stop: &dyn Fn() -> bool) -> Result<Did, String> {
    r.safe_to_write()?;
    let name = name.trim();
    let name = name.strip_prefix("monk/").unwrap_or(name);
    if name.starts_with('-') {
        return Err("A branch name cannot start with a dash.".into());
    }
    let safe: String = name.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '-' }).take(60).collect();
    let safe = safe.split('-').filter(|p| !p.is_empty()).collect::<Vec<_>>().join("-");
    if safe.is_empty() {
        return Err("Give the branch a name made of letters or numbers.".into());
    }
    let full = format!("monk/{safe}");
    let s = r.git(&["switch", "-c", &full], stop)?;
    if !s.ok() {
        return Err(format!("Git could not make the branch {full}.\n{}", tail(&s.all)));
    }
    did(format!("Made the branch {full} and switched to it."))
}

fn commit(r: &Repo, dir: &Path, message: &str, files: &[String], stop: &dyn Fn() -> bool) -> Result<Did, String> {
    r.safe_to_write()?;
    let message = message.trim();
    if message.is_empty() {
        return Err("Say what the commit is about.".into());
    }
    let now = r.branch_now(stop)?;
    let main = r.git(&["symbolic-ref", "--quiet", "--short", "refs/remotes/origin/HEAD"], stop)?;
    if now == "main" || now == "master" || main.out.trim().strip_prefix("origin/") == Some(now.as_str()) {
        return Err("Make a branch first.".into());
    }
    let mut changes = r.changes(stop)?;
    if !files.is_empty() {
        let mut wanted = vec![];
        for f in files {
            let f = r.name(dir, f)?;
            if !changes.iter().any(|(_, p)| under(p, &f)) {
                return Err(format!("\"{f}\" has no change to commit, or is a private file."));
            }
            wanted.push(f);
        }
        changes.retain(|(_, p)| wanted.iter().any(|f| under(p, f)));
    }
    if changes.is_empty() {
        return Err("There is nothing to commit.".into());
    }
    // The lists go in a file: a command line is too short for many files, and input is closed.
    let list = std::env::temp_dir().join(format!("monk-git-{}", folder::hash(&crate::keys::new_key())));
    let with = |paths: Vec<&str>, args: &[&str]| -> Result<(), String> {
        std::fs::write(&list, paths.join("\0")).map_err(|_| "The computer could not write a temporary file.")?;
        let mut c = r.command();
        c.args(args).arg(format!("--pathspec-from-file={}", list.display())).arg("--pathspec-file-nul");
        let done = run(c, GIT_TIME, stop);
        std::fs::remove_file(&list).ok();
        let done = done?;
        if done.ok() { Ok(()) } else { Err(format!("Git could not commit.\n{}", done.cut_off.clone().unwrap_or_else(|| tail(&done.all)))) }
    };
    // A staged change is already in Git's list, and adding a file it has already removed fails.
    let add: Vec<&str> = changes.iter().filter(|(s, _)| !s.ends_with(' ')).map(|(_, p)| p.as_str()).collect();
    if !add.is_empty() {
        with(add, &["add", "-A"])?;
    }
    with(changes.iter().map(|(_, p)| p.as_str()).collect(), &["commit", "--quiet", &format!("--message={message}")])?;
    let id = r.git(&["rev-parse", "--short", "HEAD"], stop)?;
    did(format!("Committed {} file(s) on {now} as {}.", changes.len(), id.out.trim()))
}

// Only the monk/ branch that is checked out, never forced.
fn push_branch(r: &Repo, stop: &dyn Fn() -> bool) -> Result<String, String> {
    r.safe_to_write()?;
    let now = r.branch_now(stop)?;
    if !now.starts_with("monk/") {
        return Err("Only a monk/ branch can be sent. Make a branch first.".into());
    }
    let spec = format!("refs/heads/{now}:refs/heads/{now}");
    let p = r.git(&["push", "--no-follow-tags", "--recurse-submodules=no", "--set-upstream", "origin", &spec], stop)?;
    if !p.ok() {
        // The server's own words stay out: a stranger can write them.
        let all = p.all.to_lowercase();
        let why = if all.contains("rejected") {
            "The branch on GitHub has work this one does not."
        } else if all.contains("authentication") || all.contains("permission denied") || all.contains("could not read username") {
            "Git is not signed in, or may not write to that project."
        } else if all.contains("does not appear to be") || all.contains("no such remote") {
            "This project has no GitHub address named origin."
        } else {
            "Check the internet and try again."
        };
        return Err(format!("Git could not send the branch. {why}"));
    }
    Ok(now)
}

const NOT_ON_GITHUB: &str = "This project is not on GitHub.";
const NO_GH: &str = "GitHub's gh tool is not installed. Install it from cli.github.com, then run: gh auth login";
const NOT_SIGNED: &str = "GitHub's gh tool is not signed in. In a terminal, run: gh auth login";

// gh, in the project. gh runs git itself, so the same switch goes along.
fn gh(r: &Repo, args: &[&str], stop: &dyn Fn() -> bool) -> Result<Ran, String> {
    let mut c = Command::new(find("gh", &r.top).ok_or(NO_GH)?);
    c.current_dir(&r.top).args(args);
    c.envs([("GH_PROMPT_DISABLED", "1"), ("GH_PAGER", "cat"), ("NO_COLOR", "1"), ("GIT_TERMINAL_PROMPT", "0"), ("GIT_OPTIONAL_LOCKS", "0")]);
    c.envs([("GIT_CONFIG_COUNT", "1"), ("GIT_CONFIG_KEY_0", "core.fsmonitor"), ("GIT_CONFIG_VALUE_0", "false")]);
    let g = run(c, GIT_TIME, stop)?;
    if let Some(why) = &g.cut_off {
        return Err(why.clone());
    }
    // Asked first: gh's words for this also say "gh auth login".
    if !g.ok() && (g.all.contains("known GitHub host") || g.all.contains("no git remotes")) {
        return Err(NOT_ON_GITHUB.into());
    }
    if g.code == Some(4) || (!g.ok() && g.all.contains("gh auth login")) {
        return Err(NOT_SIGNED.into());
    }
    Ok(g)
}

fn push(r: &Repo, title: &str, body: &str, stop: &dyn Fn() -> bool) -> Result<Did, String> {
    let title = title.trim();
    if title.is_empty() {
        return Err("Give the pull request a title.".into());
    }
    let now = push_branch(r, stop)?;
    let g = gh(r, &["pr", "create", "--draft", &format!("--head={now}"), &format!("--title={title}"), &format!("--body={}", body.trim())], stop).map_err(|e| format!("Sent {now}, but opened no pull request. {e}"))?;
    match g.all.split_whitespace().rfind(|w| w.starts_with("https://")) {
        Some(a) if g.ok() => did(format!("Sent {now} and opened a draft pull request: {a}")),
        Some(a) if g.all.contains("already exists") => did(format!("Sent {now}. Its pull request is already open: {a}")),
        _ => Err(format!("Sent {now}, but GitHub would not open a pull request. Open it on GitHub yourself.")),
    }
}

fn github(r: &Repo, what: &str, number: Option<u64>, stop: &dyn Fn() -> bool) -> Result<Did, String> {
    let n = number.map(|n| n.to_string());
    let args: Vec<&str> = match (what, n.as_deref()) {
        ("issues", _) => vec!["issue", "list", "--limit", "30"],
        ("issue", Some(n)) => vec!["issue", "view", n],
        ("issue", None) => return Err("Say the issue number.".into()),
        ("pulls", _) => vec!["pr", "list", "--limit", "30"],
        ("checks", Some(n)) => vec!["pr", "checks", n],
        ("checks", None) => vec!["pr", "checks"],
        _ => return Err("Say what to look at: issues, issue, pulls or checks.".into()),
    };
    let g = gh(r, &args, stop)?;
    // "checks" exits with an error when a check failed or is still running, which is the answer.
    if !g.ok() && !(what == "checks" && !g.out.trim().is_empty()) {
        return Err(format!("GitHub could not show that.\n{}", tail(&g.all)));
    }
    let mut text = if g.out.trim().is_empty() { "Nothing there.".into() } else { tail(&g.out) };
    // Without a terminal, --comments prints only the comments, so the issue itself is asked for on its own.
    if let ("issue", Some(n)) = (what, n.as_deref()) {
        let said = gh(r, &["issue", "view", n, "--comments"], stop)?;
        if said.ok() && !said.out.trim().is_empty() {
            let body: String = g.out.chars().take(SHOWN / 2).collect();
            let skip = said.out.chars().count().saturating_sub(SHOWN / 2);
            text = format!("{}\n\nComments:\n{}", body.trim_end(), said.out.chars().skip(skip).collect::<String>().trim_end());
        }
    }
    Ok(Did { text, outside: true, changed: false })
}

// The project's own test command, from the files that say what kind of project it is.
fn test_command(dir: &Path) -> Option<Vec<&'static str>> {
    let has = |f: &str| dir.join(f).is_file();
    let read = |f: &str| std::fs::read_to_string(dir.join(f)).unwrap_or_default();
    let package: Value = serde_json::from_str(&read("package.json")).unwrap_or_default();
    if package["scripts"]["test"].as_str().is_some_and(|s| !s.contains("no test specified")) {
        let with = if has("pnpm-lock.yaml") { "pnpm" } else if has("yarn.lock") { "yarn" } else { "npm" };
        return Some(vec![with, "test"]);
    }
    if has("Cargo.toml") {
        return Some(vec!["cargo", "test"]);
    }
    if has("pyproject.toml") || has("pytest.ini") || has("setup.py") || has("tox.ini") {
        return Some(vec![if cfg!(windows) { "python" } else { "python3" }, "-m", "pytest"]);
    }
    if has("go.mod") {
        return Some(vec!["go", "test", "./..."]);
    }
    if read("Makefile").lines().any(|l| l.starts_with("test:")) {
        return Some(vec!["make", "test"]);
    }
    let net = std::fs::read_dir(dir).into_iter().flatten().flatten().any(|e| e.path().extension().is_some_and(|x| x == "sln" || x == "csproj"));
    net.then(|| vec!["dotnet", "test"])
}

// A program in the project, without the user's keys in its environment.
fn program(name: &str, args: &[String], dir: &Path) -> Result<Command, String> {
    let dir = plain(dir);
    let path = find(name, &dir).ok_or_else(|| format!("There is no program called \"{name}\" on this computer."))?;
    let mut c = Command::new(path);
    c.args(args).current_dir(&dir);
    no_keys(&mut c);
    Ok(c)
}

// Keys in the user's own settings are not for programs that a job starts.
pub(super) fn no_keys(c: &mut Command) {
    for (k, _) in std::env::vars_os() {
        let u = k.to_string_lossy().to_uppercase();
        if ["KEY", "TOKEN", "SECRET", "PASSWORD"].iter().any(|w| u.contains(w)) {
            c.env_remove(&k);
        }
    }
}

fn test(dir: &Path, time: Duration, stop: &dyn Fn() -> bool) -> Result<Did, String> {
    let cmd = test_command(dir).ok_or("This project has no test command that Monk AI knows.")?;
    let args: Vec<String> = cmd[1..].iter().map(|s| s.to_string()).collect();
    let r = run(program(cmd[0], &args, dir)?, time, stop)?;
    let how = match &r.cut_off {
        Some(why) => format!("The tests did not finish. {why}"),
        None if r.ok() => "The tests passed.".into(),
        None => format!("The tests failed (exit {}).", r.exit()),
    };
    // The project's own output: marking it as outside text would make every later edit ask again.
    did(format!("{how}\n$ {}\n{}", cmd.join(" "), tail(&r.all)))
}

fn command(name: &str, args: &[String], dir: &Path, time: Duration, stop: &dyn Fn() -> bool) -> Result<Did, String> {
    if name.trim().is_empty() {
        return Err("Say which program to run.".into());
    }
    if name.starts_with('-') {
        return Err("That is not a program name.".into());
    }
    let r = run(program(name, args, dir)?, time, stop)?;
    let how = r.cut_off.clone().unwrap_or_else(|| format!("Exit {}.", r.exit()));
    // Once it ran it may have changed things, however it ended, so this is never an error.
    Ok(Did { text: format!("{how}\n{}", tail(&r.all)), outside: true, changed: true })
}

pub fn go(action: &str, args: &Value, folder: Option<&Path>, stop: &dyn Fn() -> bool) -> Result<Did, String> {
    let dir = folder.ok_or("Jobs only work in folders you picked.")?;
    let t = |k: &str| args[k].as_str().unwrap_or("");
    let repo = || Repo::open(dir, stop);
    match action {
        "git.look" => look(&repo()?, dir, t("what"), t("file"), stop),
        "git.branch" => branch(&repo()?, t("name"), stop),
        "git.commit" => {
            // One name on its own is taken as a list of one.
            let files = match args["files"].as_str() {
                Some(one) if !one.trim_start().starts_with('[') && !one.trim().is_empty() => vec![one.into()],
                _ => list(&args["files"])?,
            };
            commit(&repo()?, dir, t("message"), &files, stop)
        }
        "git.push" => push(&repo()?, t("title"), t("text"), stop),
        "github.look" => github(&repo()?, t("what"), args["number"].as_u64().or_else(|| t("number").trim_start_matches('#').parse().ok()), stop),
        "project.test" => test(dir, TEST_TIME, stop),
        "cmd.run" => command(t("program"), &list(&args["args"])?, dir, CMD_TIME, stop),
        _ => Err("Jobs cannot do that.".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::folder::tests::dir;
    use serde_json::json;

    const ON: &dyn Fn() -> bool = &|| false;

    fn sh(d: &Path, args: &[&str]) -> String {
        let o = Command::new("git").current_dir(plain(d)).args(args).output().unwrap();
        assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).into()
    }
    fn put(d: &Path, name: &str, text: &str) {
        std::fs::create_dir_all(d.join(name).parent().unwrap()).unwrap();
        std::fs::write(d.join(name), text).unwrap();
    }
    // A project with one commit on main. Canonical, as the gate hands it over.
    fn repo() -> PathBuf {
        let d = dir().canonicalize().unwrap();
        sh(&d, &["init", "-q", "-b", "main"]);
        for (k, v) in [("user.name", "Test"), ("user.email", "test@example.invalid"), ("commit.gpgsign", "false"), ("core.autocrlf", "false")] {
            sh(&d, &["config", k, v]);
        }
        put(&d, "a.txt", "one\n");
        sh(&d, &["add", "a.txt"]);
        sh(&d, &["commit", "-qm", "first"]);
        d
    }
    fn act(action: &str, args: Value, d: &Path) -> Result<String, String> {
        go(action, &args, Some(d), ON).map(|x| x.text)
    }

    #[test]
    fn looking_runs_none_of_the_projects_programs() {
        let d = repo();
        let marks = dir();
        let mark = marks.join("ran").to_string_lossy().replace('\\', "/");
        put(&d, ".gitattributes", "*.txt filter=x=y diff=t\n");
        for (k, n) in [("core.fsmonitor", "fs"), ("diff.external", "ext"), ("diff.t.textconv", "conv"), ("filter.x=y.clean", "clean")] {
            sh(&d, &["config", k, &format!("echo x > '{mark}-{n}'; cat")]);
        }
        let ran = || std::fs::read_dir(&marks).unwrap().map(|e| e.unwrap().path()).collect::<Vec<_>>();
        put(&d, "a.txt", "two\n");
        // Plain Git does run them, so the check below means something.
        for args in [&["status"][..], &["diff"], &["diff", "--no-ext-diff"]] {
            Command::new("git").current_dir(plain(&d)).args(args).output().unwrap();
        }
        assert_eq!(ran().len(), 4, "a trap is not armed: {:?}", ran());
        for f in ran() {
            std::fs::remove_file(f).unwrap();
        }
        put(&d, "a.txt", "three\n");
        for what in ["status", "diff", "log", "branches"] {
            act("git.look", json!({ "what": what }), &d).unwrap();
        }
        assert!(act("git.look", json!({ "what": "diff" }), &d).unwrap().contains("+three"));
        assert!(act("git.branch", json!({ "name": "x" }), &d).unwrap_err().contains("run a program"));
        assert!(ran().is_empty(), "{:?}", ran());
    }

    #[test]
    fn private_files_are_never_shown_or_committed() {
        let d = repo();
        put(&d, ".env", "PASS=hunter2\n");
        put(&d, "server.key", "hunter2\n");
        sh(&d, &["add", "-f", ".env"]);
        put(&d, "a.txt", "two\n");
        put(&d, "new.txt", "n\n");
        for what in ["status", "diff"] {
            let t = act("git.look", json!({ "what": what }), &d).unwrap();
            assert!(!t.contains(".env") && !t.contains("server.key") && !t.contains("hunter2"), "{t}");
            assert!(t.contains("a.txt") && t.contains("new.txt"));
        }
        assert!(act("git.look", json!({ "what": "log", "file": "." }), &d).unwrap().contains("first"));
        for bad in [".env", "--output=x", "../x"] {
            assert!(act("git.look", json!({ "what": "diff", "file": bad }), &d).is_err(), "{bad}");
        }
        assert_eq!(act("git.commit", json!({ "message": "m" }), &d).unwrap_err(), "Make a branch first.");
        assert_eq!(act("git.branch", json!({ "name": "Fix the Bug! ../x" }), &d).unwrap(), "Made the branch monk/fix-the-bug-x and switched to it.");
        assert!(act("git.branch", json!({ "name": "-D" }), &d).is_err());
        assert!(act("git.commit", json!({ "message": "m", "files": [".env"] }), &d).is_err());
        assert!(act("git.commit", json!({ "message": "-F x", "files": "[\".\"]" }), &d).unwrap().starts_with("Committed 2 file(s)"));
        let in_commit = sh(&d, &["show", "--name-only", "--format=%s", "HEAD"]);
        assert_eq!(in_commit.split_whitespace().collect::<Vec<_>>(), ["-F", "x", "a.txt", "new.txt"]);
        // Deleting works too, and hooks stay off.
        put(&d, ".git/hooks/pre-commit", "#!/bin/sh\nexit 1\n");
        std::fs::remove_file(d.join("new.txt")).unwrap();
        sh(&d, &["rm", "-q", "a.txt"]);
        assert!(act("git.commit", json!({ "message": "gone" }), &d).unwrap().starts_with("Committed 2 file(s)"));
    }

    #[test]
    fn a_picked_folder_inside_a_project_stays_there() {
        let d = repo();
        put(&d, "sub/in.txt", "i\n");
        put(&d, "out.txt", "o\n");
        sh(&d, &["add", "out.txt"]);
        sh(&d, &["switch", "-qc", "monk/s"]);
        let sub = d.join("sub");
        assert!(!act("git.look", json!({ "what": "status" }), &sub).unwrap().contains("out.txt"));
        act("git.commit", json!({ "message": "m" }), &sub).unwrap();
        assert_eq!(sh(&d, &["show", "--name-only", "--format=", "HEAD"]).trim(), "sub/in.txt");
        // Settings that point Git at other files are refused.
        sh(&d, &["config", "core.worktree", &plain(&dir()).to_string_lossy()]);
        assert!(act("git.look", json!({ "what": "status" }), &d).is_err());
    }

    #[test]
    fn push_sends_only_the_monk_branch_and_never_forces() {
        let (d, bare) = (repo(), dir());
        sh(&bare, &["init", "-q", "--bare", "-b", "main"]);
        sh(&d, &["remote", "add", "origin", &plain(&bare).to_string_lossy()]);
        let r = Repo::open(&d, ON).unwrap();
        assert!(push_branch(&r, ON).unwrap_err().contains("monk/"));
        sh(&d, &["switch", "-qc", "monk/p"]);
        sh(&d, &["tag", "-a", "v1", "-m", "v1"]);
        sh(&d, &["config", "push.followTags", "true"]);
        assert_eq!(push_branch(&r, ON).unwrap(), "monk/p");
        assert_eq!(sh(&bare, &["for-each-ref", "--format=%(refname)"]).trim(), "refs/heads/monk/p");
        sh(&d, &["commit", "-q", "--amend", "-m", "rewritten"]);
        assert!(push_branch(&r, ON).unwrap_err().contains("has work this one does not"));
        sh(&d, &["config", "credential.helper", "!echo hi"]);
        assert!(push_branch(&Repo::open(&d, ON).unwrap(), ON).unwrap_err().contains("run a program"));
    }

    fn node() -> bool {
        find("node", Path::new(".")).is_some()
    }

    #[test]
    fn a_timeout_or_stop_ends_the_children_too() {
        if !node() {
            return;
        }
        let d = dir();
        put(&d, "child.js", "setTimeout(() => require('fs').writeFileSync(process.argv[2], 'x'), 2500)\n");
        // With "quit" the parent ends at once and leaves its child holding the pipes.
        put(&d, "parent.js", "require('child_process').spawn(process.execPath, ['child.js', process.argv[2]], { stdio: 'inherit' }).unref(); console.log('up'); if (!process.argv[3]) setInterval(() => {}, 1000)\n");
        let args = |m: &str, more: &[&str]| ["parent.js", m].iter().chain(more).map(|s| s.to_string()).collect::<Vec<_>>();
        let t = command("node", &args("late", &[]), &d, Duration::from_millis(1200), ON).unwrap();
        assert!(t.text.starts_with("Stopped after") && t.text.contains("up") && t.changed && t.outside, "{}", t.text);
        let begun = Instant::now();
        let s = command("node", &args("stopped", &[]), &d, CMD_TIME, &|| begun.elapsed() > Duration::from_millis(1200)).unwrap();
        assert!(s.text.starts_with("Stopped.") && s.changed);
        let left = command("node", &args("left", &["quit"]), &d, CMD_TIME, ON).unwrap();
        assert!(left.text.starts_with("Exit 0."), "{}", left.text);
        std::thread::sleep(Duration::from_millis(3200));
        for m in ["late", "stopped", "left"] {
            assert!(!d.join(m).exists(), "{m}");
        }
    }

    #[test]
    fn commands_get_no_keys_and_no_shell() {
        if !node() {
            return;
        }
        // Nothing else reads these names.
        unsafe { std::env::set_var("MONK_TEST_API_KEY", "abc") };
        unsafe { std::env::set_var("Monk_Test_Token", "abc") };
        let d = dir().canonicalize().unwrap();
        let code = "console.log(Object.keys(process.env).filter(k => /MONK_TEST/i.test(k)).length, process.argv[1], process.cwd())";
        let t = act("cmd.run", json!({ "program": "node", "args": serde_json::to_string(&["-e", code, "a && echo $HOME"]).unwrap() }), &d).unwrap();
        assert!(t.starts_with("Exit 0.\n0 a && echo $HOME ") && !t.contains(r"\\?\"), "{t}");
        assert!(act("cmd.run", json!({ "program": "" }), &d).is_err());
        assert!(act("cmd.run", json!({ "program": "no-such-program-monk" }), &d).is_err());
        let long = command("node", &["-e".into(), "process.stdout.write('a'.repeat(300000) + 'END')".into()], &d, CMD_TIME, ON).unwrap().text;
        assert!(long.ends_with("END") && long.chars().count() < SHOWN + 100);
    }

    #[test]
    fn the_projects_own_tests_are_found_and_run() {
        let d = dir().canonicalize().unwrap();
        assert!(test_command(&d).is_none());
        put(&d, "Makefile", "test:\n\ttrue\n");
        assert_eq!(test_command(&d).unwrap(), ["make", "test"]);
        put(&d, "Cargo.toml", "");
        assert_eq!(test_command(&d).unwrap(), ["cargo", "test"]);
        put(&d, "package.json", r#"{"scripts":{"test":"node -e \"console.log('ran-it');process.exit(3)\""}}"#);
        put(&d, "yarn.lock", "");
        assert_eq!(test_command(&d).unwrap(), ["yarn", "test"]);
        std::fs::remove_file(d.join("yarn.lock")).unwrap();
        if find("npm", &d).is_none() {
            return;
        }
        let t = go("project.test", &json!({}), Some(&d), ON).unwrap();
        assert!(t.text.starts_with("The tests failed") && t.text.contains("ran-it") && !t.changed && !t.outside, "{}", t.text);
    }
}
