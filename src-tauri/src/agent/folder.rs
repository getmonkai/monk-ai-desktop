// Files in the folders the user picked for a job. Every change returns what was there before, for Undo.
use std::path::{Component, Path, PathBuf};

const READ_MAX: u64 = 1024 * 1024;
pub const KEEP_MAX: u64 = 20 * 1024 * 1024;
const SEEN_MAX: usize = 20_000;
const SKIP: [&str; 6] = [".git", "node_modules", "target", "dist", "build", ".venv"];

// A file as it was before a step. before None: it was not there. after None: the step took it away.
#[derive(Debug, Clone, PartialEq)]
pub struct Before {
    pub path: PathBuf,
    pub before: Option<Vec<u8>>,
    pub after: Option<String>,
}

pub fn hash(b: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(b).iter().map(|x| format!("{x:02x}")).collect()
}

// Keys and passwords are never shown to a model, and Git's own folder is changed only through Git. What is in Monk AI's own
// folder or PowerShell's would run by itself later.
pub(super) fn private(p: &Path) -> bool {
    let n = p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    let ext = n.rsplit('.').next().unwrap_or("");
    n.starts_with(".env") || n.starts_with("id_rsa") || n.starts_with("id_ed25519") || [".npmrc", ".netrc", ".git-credentials", "credentials.json", ".pypirc"].contains(&n.as_str()) || ["pem", "key", "p8", "p12", "pfx", "kdbx", "keystore", "jks"].contains(&ext)
        || p.components().any(|c| [".git", ".ssh", ".aws", ".gnupg", "ai.monk.desktop", "windowspowershell", "powershell"].contains(&c.as_os_str().to_string_lossy().to_lowercase().as_str()))
}

// On another computer. Only asking whether such a path exists already signs in there, so this looks at the name alone.
fn far(p: &Path) -> bool {
    use std::path::Prefix::{Disk, VerbatimDisk};
    matches!(p.components().next(), Some(Component::Prefix(x)) if !matches!(x.kind(), Disk(_) | VerbatimDisk(_)))
}

// Folders of the system and of other programs: what is changed there can start by itself.
fn system(p: &Path) -> bool {
    let of = ["ProgramData", "windir", "ProgramFiles", "ProgramFiles(x86)"].iter().filter_map(|k| std::env::var_os(k).map(PathBuf::from));
    let own = [dirs::data_dir(), dirs::data_local_dir(), dirs::config_dir()].into_iter().flatten();
    let fixed = ["/etc", "/usr", "/bin", "/sbin", "/opt", "/var", "/boot", "/root", "/System", "/Library"].map(PathBuf::from);
    // Tests work in the temp folder, which is inside one of these.
    if cfg!(test) && std::env::temp_dir().canonicalize().is_ok_and(|t| p.starts_with(t)) {
        return false;
    }
    of.chain(own).chain(fixed).any(|d| d.canonicalize().is_ok_and(|d| p.starts_with(d)))
}

// A path with spaces in the middle of a sentence: only the disk knows where it ends, so the longest folder that is there
// counts. A file in it means its folder.
pub fn spaced(text: &str) -> Option<String> {
    let text = text.trim();
    // Looking at a network address would already sign in there.
    if !Path::new(text).is_absolute() || text.replace('\\', "/").starts_with("//") {
        return None;
    }
    let ends = text.match_indices(' ').map(|(i, _)| i).chain([text.len()]);
    ends.collect::<Vec<_>>().into_iter().rev().take(60).find_map(|i| {
        let p = Path::new(text[..i].trim_end_matches([' ', ',', ';', ':', '!', '?', '.', '"', '\'', '”', '’']));
        let p = if p.is_file() { p.parent()? } else { p };
        p.is_dir().then(|| p.display().to_string())
    })
}

// Where a name from the model points, and the picked folder it is in. Links are followed first, so none can lead outside.
// A folder a job asks for: one of the user's own by its name, or by its whole path. The user says yes to it once.
pub fn find(name: &str) -> Result<PathBuf, String> {
    let name = name.trim().trim_end_matches(['/', '\\']);
    // Looking at a network address would already sign in there.
    if name.replace('\\', "/").starts_with("//") {
        return Err("Folders of other computers are closed to jobs.".into());
    }
    let (first, rest) = name.split_once(['/', '\\']).unwrap_or((name, ""));
    let own = match first.to_lowercase().trim_start_matches("my ") {
        "downloads" | "download" => dirs::download_dir(),
        "documents" => dirs::document_dir(),
        "desktop" => dirs::desktop_dir(),
        "pictures" | "photos" => dirs::picture_dir(),
        "music" => dirs::audio_dir(),
        "videos" => dirs::video_dir(),
        _ => None,
    };
    if Path::new(rest).has_root() || matches!(Path::new(rest).components().next(), Some(Component::Prefix(_))) {
        return Err("That folder does not exist.".into());
    }
    let p = match own {
        Some(o) => o.join(rest),
        None if Path::new(name).is_absolute() => PathBuf::from(name),
        None => return Err("Say which folder it is, such as Downloads or Documents/Taxes, or ask the user.".into()),
    };
    if p.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err("That folder does not exist.".into());
    }
    small(&p)?;
    let real = p.canonicalize().map_err(|_| "That folder does not exist.")?;
    if private(&real) {
        return Err("Files with keys or passwords are closed to jobs.".into());
    }
    if far(&real) || system(&real) {
        return Err("That folder belongs to the system or to other programs, so it is closed to jobs.".into());
    }
    Ok(p)
}

// The whole disk or the whole home folder would make "only in folders you picked" mean nothing.
pub fn small(f: &Path) -> Result<(), String> {
    let real = f.canonicalize().map_err(|_| "That folder does not exist.".to_string())?;
    let home = dirs::home_dir().and_then(|h| h.canonicalize().ok());
    if !real.is_dir() || home.is_some_and(|h| h.starts_with(&real)) {
        return Err("Pick a smaller folder, such as one project.".into());
    }
    Ok(())
}

pub fn place(folders: &[PathBuf], name: &str) -> Result<(PathBuf, PathBuf), String> {
    let out = || format!("\"{name}\" is not in a folder you picked for this job.");
    let first = folders.first().ok_or_else(|| "This job has no folder.".to_string())?;
    let asked = Path::new(name.trim());
    let full = if asked.is_absolute() { asked.to_path_buf() } else { first.join(asked) };
    // "file.txt:hidden" is a second, hidden file on Windows.
    let odd = full.components().any(|c| matches!(c, Component::ParentDir) || matches!(c, Component::Normal(x) if x.to_string_lossy().contains(':')));
    if odd {
        return Err(out());
    }
    if far(&full) && !folders.iter().any(|f| full.starts_with(f) || f.canonicalize().is_ok_and(|c| full.starts_with(c))) {
        return Err(out());
    }
    let near = full.ancestors().find(|a| a.symlink_metadata().is_ok()).ok_or_else(out)?;
    let real = near.canonicalize().map_err(|_| out())?;
    let real = match full.strip_prefix(near) {
        Ok(rest) if !rest.as_os_str().is_empty() => real.join(rest),
        _ => real,
    };
    let root = folders.iter().find(|f| f.canonicalize().is_ok_and(|c| real.starts_with(c))).ok_or_else(out)?;
    if private(&real) {
        return Err("Files with keys or passwords are closed to jobs.".into());
    }
    Ok((real, root.clone()))
}

pub fn read(p: &Path, from: usize, lines: usize) -> Result<String, String> {
    if p.metadata().map_err(|_| "There is no such file.")?.len() > READ_MAX {
        return Err("That file is over 1 MB, too big to read.".into());
    }
    let t = std::fs::read_to_string(p).map_err(|_| "That file is not text.".to_string())?;
    let total = t.lines().count();
    let from = from.max(1);
    let part: Vec<&str> = t.lines().skip(from - 1).take(lines).collect();
    let end = from - 1 + part.len();
    Ok(if end < total { format!("{}\n[Lines {from} to {end} of {total}]", part.join("\n")) } else { part.join("\n") })
}

fn walk(dir: &Path, f: &mut impl FnMut(&Path, bool) -> bool) {
    let (mut stack, mut seen) = (vec![dir.to_path_buf()], 0);
    while let Some(d) = stack.pop() {
        let mut all: Vec<_> = std::fs::read_dir(&d).into_iter().flatten().flatten().collect();
        all.sort_by_key(|e| e.file_name());
        for e in all {
            seen += 1;
            let Ok(t) = e.file_type() else { continue };
            let p = e.path();
            if seen > SEEN_MAX {
                return;
            }
            if t.is_symlink() || SKIP.contains(&e.file_name().to_string_lossy().as_ref()) || private(&p) {
                continue;
            }
            if !f(&p, t.is_dir()) {
                return;
            }
            if t.is_dir() {
                stack.push(p);
            }
        }
    }
}

fn shown(root: &Path, p: &Path) -> String {
    p.strip_prefix(root).unwrap_or(p).to_string_lossy().replace('\\', "/")
}

fn last(p: &Path) -> String {
    p.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

pub fn list(dir: &Path) -> Result<String, String> {
    if !dir.is_dir() {
        return Err("That is not a folder.".into());
    }
    let mut out = vec![];
    walk(dir, &mut |p, is_dir| {
        out.push(format!("{}{}", shown(dir, p), if is_dir { "/" } else { "" }));
        out.len() < 200
    });
    out.sort();
    Ok(if out.is_empty() { "The folder is empty.".into() } else { out.join("\n") })
}

pub fn search(dir: &Path, what: &str) -> Result<String, String> {
    let w = what.trim().to_lowercase();
    if w.is_empty() {
        return Err("Say what to search for.".into());
    }
    let all = hits(dir, &|l| l.contains(&w));
    if !all.is_empty() {
        return Ok(all.join("\n"));
    }
    // Small models search for a whole question. Then a line with any of its longer words counts.
    let words: Vec<&str> = w.split(|c: char| !c.is_alphanumeric()).filter(|x| x.chars().count() > 3).collect();
    let any = hits(dir, &|l| words.iter().any(|x| l.contains(x)));
    Ok(if any.is_empty() { format!("Nothing found for \"{what}\". Read the files that could hold it.") } else { format!("Not the whole phrase, but some of its words:\n{}", any.join("\n")) })
}

// fits gets names and lines in lower case.
fn hits(dir: &Path, fits: &dyn Fn(&str) -> bool) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    walk(dir, &mut |p, is_dir| {
        if is_dir {
            return true;
        }
        let name = shown(dir, p);
        if fits(&name.to_lowercase()) {
            out.push(name.clone());
        }
        if p.metadata().is_ok_and(|m| m.len() <= READ_MAX) {
            if let Ok(t) = std::fs::read_to_string(p) {
                for (i, l) in t.lines().enumerate().filter(|(_, l)| fits(&l.to_lowercase())).take(5) {
                    out.push(format!("{name}:{}: {}", i + 1, l.trim().chars().take(200).collect::<String>()));
                }
            }
        }
        out.len() < 60
    });
    out
}

fn now(p: &Path) -> Result<Option<Vec<u8>>, String> {
    match p.metadata() {
        Err(_) => Ok(None),
        Ok(m) if m.is_dir() => Err("That is a folder, not a file.".into()),
        Ok(m) if m.len() > KEEP_MAX => Err("That file is over 20 MB. Undo could not keep it, so it was left alone.".into()),
        Ok(_) => std::fs::read(p).map(Some).map_err(|_| "The computer could not read that file.".into()),
    }
}

// What a step is about to do. Worked out before anything is written, so the earlier version is saved first.
pub struct Plan {
    pub keep: Vec<Before>,
    write: Vec<(PathBuf, Option<Vec<u8>>)>,
    pub said: String,
}

pub fn plan_write(p: &Path, text: &str) -> Result<Plan, String> {
    let before = now(p)?;
    let said = match &before {
        Some(b) => format!("Saved the file.{}", told(&String::from_utf8_lossy(b), text)),
        None => "Made the file.".into(),
    };
    Ok(Plan { keep: vec![Before { path: p.into(), before, after: Some(hash(text.as_bytes())) }], write: vec![(p.into(), Some(text.as_bytes().to_vec()))], said })
}

// What a change left behind. A small model took three lines out while adding one, and called the job done.
fn told(before: &str, after: &str) -> String {
    let gone: Vec<&str> = before.lines().filter(|l| !l.trim().is_empty() && !after.lines().any(|a| a == *l)).take(5).collect();
    let gone = if gone.is_empty() { String::new() } else { format!(" Lines that are gone now: {}.", gone.join(" | ")) };
    let gone: String = gone.chars().take(400).collect();
    if after.chars().count() > 1200 { gone } else { format!("{gone} It now says:\n{after}") }
}

pub fn plan_add(p: &Path, text: &str) -> Result<Plan, String> {
    if text.trim().is_empty() {
        return Err("Say what to add.".into());
    }
    let t = String::from_utf8(now(p)?.unwrap_or_default()).map_err(|_| "That file is not text.")?;
    let end = if t.contains("\r\n") { "\r\n" } else { "\n" };
    let text = text.trim_matches('\n').replace("\r\n", "\n").replace('\n', end);
    let gap = if t.is_empty() || t.ends_with('\n') { "" } else { end };
    plan_write(p, &format!("{t}{gap}{text}{end}"))
}

pub fn plan_edit(p: &Path, old: &str, new: &str) -> Result<Plan, String> {
    let before = now(p)?.ok_or("There is no such file.")?;
    let t = String::from_utf8(before).map_err(|_| "That file is not text.")?;
    // Files from Windows end lines with two characters, and models write one.
    let crlf = t.contains("\r\n");
    let fit = |s: &str| if crlf { s.replace("\r\n", "\n").replace('\n', "\r\n") } else { s.to_string() };
    let (old, new) = (fit(old), fit(new));
    match t.matches(old.as_str()).count() {
        _ if old.is_empty() => Err("Say which text to replace.".into()),
        0 => Err("That text is not in the file. Read the file again and copy it exactly.".into()),
        1 => {
            let after = t.replacen(old.as_str(), &new, 1);
            plan_write(p, &after).map(|x| Plan { said: format!("Changed the file.{}", told(&t, &after)), ..x })
        },
        n => Err(format!("That text is in the file {n} times. Include more of the text around it.")),
    }
}

pub fn plan_move(from: &Path, to: &Path) -> Result<Plan, String> {
    if to.exists() {
        return Err("There is already a file with that name.".into());
    }
    let b = now(from)?.ok_or("There is no such file.")?;
    let h = hash(&b);
    Ok(Plan { keep: vec![Before { path: from.into(), before: Some(b.clone()), after: None }, Before { path: to.into(), before: None, after: Some(h) }], write: vec![(to.into(), Some(b)), (from.into(), None)], said: format!("Moved the file. {} is now {}.", last(from), last(to)) })
}

pub fn plan_delete(p: &Path) -> Result<Plan, String> {
    let b = now(p)?.ok_or("There is no such file.")?;
    Ok(Plan { keep: vec![Before { path: p.into(), before: Some(b), after: None }], write: vec![(p.into(), None)], said: "Deleted the file.".into() })
}

fn put(p: &Path, b: Option<&[u8]>) -> Result<(), String> {
    let no = |_| "The computer could not write that file.".to_string();
    let Some(b) = b else { return std::fs::remove_file(p).map_err(no) };
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).map_err(no)?;
    }
    let tmp = p.with_file_name(format!(".monk-tmp-{}", std::process::id()));
    std::fs::write(&tmp, b).and_then(|()| std::fs::rename(&tmp, p)).map_err(|e| {
        std::fs::remove_file(&tmp).ok();
        no(e)
    })
}

// Windows notes on a file that it came from the internet, and asks before it runs. A change must not wipe that.
#[cfg(windows)]
fn mark(p: &Path) -> PathBuf {
    let mut n = p.as_os_str().to_owned();
    n.push(":Zone.Identifier");
    n.into()
}

impl Plan {
    pub fn go(self) -> Result<String, String> {
        #[cfg(windows)]
        let from_web = self.write.iter().find_map(|(p, _)| std::fs::read(mark(p)).ok());
        for (p, b) in &self.write {
            put(p, b.as_deref())?;
            #[cfg(windows)]
            if let (Some(m), Some(_)) = (&from_web, b) {
                let _ = std::fs::write(mark(p), m);
            }
        }
        Ok(self.said)
    }
}

// All or nothing: a file changed since by someone else stops the whole Undo.
pub fn undo(all: &[Before]) -> Result<(), String> {
    for b in all {
        let is = now(&b.path)?;
        if is.as_deref().map(hash) != b.after && is != b.before {
            return Err(format!("\"{}\" was changed after that, so nothing was undone.", b.path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()));
        }
    }
    for b in all {
        if b.before.is_some() || b.path.exists() {
            put(&b.path, b.before.as_deref())?;
        }
    }
    Ok(())
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("monk-agent-{}", hash(&crate::keys::new_key())[..12].to_string()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn names_cannot_leave_the_folder() {
        let (d, other) = (dir(), dir());
        std::fs::write(other.join("x.txt"), "x").unwrap();
        let f = [d.clone()];
        assert!(place(&f, "a/new.txt").is_ok());
        for bad in ["../x.txt", "a/../../x", other.join("x.txt").to_str().unwrap(), ".env", "sub/.git/config", "my.pem", ".env.local"] {
            assert!(place(&f, bad).is_err(), "{bad}");
        }
        #[cfg(windows)]
        assert!(place(&f, "a.txt:hidden").is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&other, d.join("link")).unwrap();
            assert!(place(&f, "link/x.txt").is_err());
        }
    }

    #[test]
    fn edits_need_one_exact_match_and_undo_takes_them_back() {
        let d = dir();
        let p = d.join("a.txt");
        std::fs::write(&p, "one\r\ntwo\r\none\r\n").unwrap();
        assert!(plan_edit(&p, "one", "x").is_err());
        assert!(plan_edit(&p, "zero", "x").is_err());
        let plan = plan_edit(&p, "one\ntwo", "1\n2").unwrap();
        let kept = plan.keep.clone();
        plan.go().unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "1\r\n2\r\none\r\n");
        undo(&kept).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "one\r\ntwo\r\none\r\n");
    }

    #[test]
    fn undo_restores_deleted_and_moved_files_but_never_newer_work() {
        let d = dir();
        let (a, b) = (d.join("a.txt"), d.join("sub/b.txt"));
        std::fs::write(&a, "hi").unwrap();
        let m = plan_move(&a, &b).unwrap();
        let kept = m.keep.clone();
        m.go().unwrap();
        assert!(!a.exists() && b.exists());
        undo(&kept).unwrap();
        assert!(a.exists() && !b.exists());
        let del = plan_delete(&a).unwrap();
        let kept = del.keep.clone();
        del.go().unwrap();
        std::fs::write(&a, "mine now").unwrap();
        assert!(undo(&kept).is_err());
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "mine now");
    }
}
