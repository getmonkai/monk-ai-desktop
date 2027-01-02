// Automatic backup on the computer: a copy the window made and locked with the person's passphrase (cache folder) goes to a
// folder they chose. The window never names that folder, so it cannot write or delete anywhere else.
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tauri::Manager;

use crate::{Shared, link, phone::Phone, updates};

type Res<T> = Result<T, String>;
const FOLDER_FILE: &str = "backup-folder";
const KEPT: usize = 3;

fn text(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn picked(data: &Path) -> Option<PathBuf> {
    std::fs::read_to_string(data.join(FOLDER_FILE)).ok().filter(|p| !p.is_empty()).map(PathBuf::from)
}

// A test copy keeps its backups with its own data, never beside the real ones.
fn standard(app: &tauri::AppHandle, data: &Path) -> Res<PathBuf> {
    let base = if std::env::var("MONK_DATA_DIR").is_ok() { data.to_path_buf() } else { app.path().document_dir().map_err(text)? };
    Ok(base.join("Monk AI backups"))
}

// The end of every name this computer gives its backups. The computer's own name is in it: two computers may share one
// synced folder, and neither may delete the other's.
fn ending(computer: &str) -> String {
    let name: String = computer.chars().filter(|c| c.is_alphanumeric() || " -_".contains(*c)).collect();
    format!(" Monk AI backup from {}.monk", if name.trim().is_empty() { "computer" } else { name.trim() })
}

// "2027-01-02 0930"
fn is_stamp(s: &str) -> bool {
    s.len() == 15 && s.bytes().enumerate().all(|(i, b)| match i { 4 | 7 => b == b'-', 10 => b == b' ', _ => b.is_ascii_digit() })
}

fn keep(from: &Path, dir: &Path, stamp: &str, end: &str) -> Res<()> {
    if !is_stamp(stamp) {
        return Err("That name is not a backup.".into());
    }
    let to = dir.join(format!("{stamp}{end}"));
    let part = to.with_extension("part");
    // Under another name until it is whole, so a full disk or a crash never leaves half a backup that looks good.
    let copied = std::fs::copy(from, &part).and_then(|_| std::fs::OpenOptions::new().write(true).open(&part)?.sync_all()).and_then(|_| std::fs::rename(&part, &to));
    if let Err(e) = copied {
        let _ = std::fs::remove_file(&part);
        return Err(text(e));
    }
    let mut mine: Vec<String> = std::fs::read_dir(dir).map_err(text)?.flatten().filter_map(|e| e.file_name().into_string().ok()).filter(|n| n.strip_suffix(end).is_some_and(is_stamp)).collect();
    mine.sort();
    for old in mine.iter().rev().skip(KEPT) {
        let _ = std::fs::remove_file(dir.join(old));
    }
    Ok(())
}

#[tauri::command]
pub fn backup_folder(app: tauri::AppHandle, shared: tauri::State<'_, Arc<Shared>>) -> Res<String> {
    Ok(picked(&shared.data_dir).map_or_else(|| standard(&app, &shared.data_dir), Ok)?.display().to_string())
}

// None when they cancel.
#[tauri::command]
pub async fn backup_pick(app: tauri::AppHandle, shared: tauri::State<'_, Arc<Shared>>) -> Res<Option<String>> {
    use tauri_plugin_dialog::DialogExt;
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog().file().pick_folder(move |f| drop(tx.send(f)));
    let Some(dir) = rx.await.map_err(text)?.and_then(|f| f.into_path().ok()) else { return Ok(None) };
    let dir = dir.display().to_string();
    std::fs::write(shared.data_dir.join(FOLDER_FILE), &dir).map_err(text)?;
    Ok(Some(dir))
}

// False: the folder they picked is not there now, such as a drive that is not plugged in.
#[tauri::command(async)]
pub fn backup_save(app: tauri::AppHandle, shared: tauri::State<'_, Arc<Shared>>, phone: tauri::State<'_, Phone>, path: String, stamp: String) -> Res<bool> {
    let _work = updates::work();
    let dir = match picked(&shared.data_dir) {
        Some(d) if !d.is_dir() => return Ok(false),
        Some(d) => d,
        None => {
            let d = standard(&app, &shared.data_dir)?;
            std::fs::create_dir_all(&d).map_err(text)?;
            d
        }
    };
    keep(&phone.path(&path)?, &dir, &stamp, &ending(link::computer_name())).map(|_| true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(d: &Path) -> Vec<String> {
        let mut n: Vec<String> = std::fs::read_dir(d).unwrap().flatten().map(|e| e.file_name().into_string().unwrap()).collect();
        n.sort();
        n
    }

    #[test]
    fn the_fourth_backup_removes_only_this_computers_oldest() {
        let d = std::env::temp_dir().join(format!("monk-backup-{}", rand::random::<u64>()));
        let dir = d.join("folder");
        std::fs::create_dir_all(&dir).unwrap();
        let from = d.join("copy.monk");
        std::fs::write(&from, b"locked").unwrap();
        let end = ending("MAX-PC");
        let others = ["2020-01-01 0000 Monk AI backup.monk", "2020-01-01 0000 Monk AI backup from LAPTOP.monk", "my 2020-01-01 0000 Monk AI backup from MAX-PC.monk", "holiday.jpg"];
        for o in others {
            std::fs::write(dir.join(o), b"x").unwrap();
        }
        for day in 1..=4 {
            keep(&from, &dir, &format!("2027-01-0{day} 0930"), &end).unwrap();
        }
        // The same minute again replaces that one.
        keep(&from, &dir, "2027-01-04 0930", &end).unwrap();
        let left = names(&dir);
        assert!(others.iter().all(|o| left.contains(&o.to_string())), "{left:?}");
        let mine: Vec<_> = left.iter().filter(|n| n.starts_with("2027")).collect();
        assert_eq!(mine, ["2027-01-02 0930 Monk AI backup from MAX-PC.monk", "2027-01-03 0930 Monk AI backup from MAX-PC.monk", "2027-01-04 0930 Monk AI backup from MAX-PC.monk"]);
        assert_eq!(std::fs::read(dir.join(mine[2])).unwrap(), b"locked");

        for bad in ["..\\..\\x", "../../evil/pathx", "2027-01-04 093", ""] {
            assert!(keep(&from, &dir, bad, &end).is_err(), "{bad}");
        }
        assert!(keep(&d.join("missing"), &dir, "2027-01-05 0930", &end).is_err());
        assert_eq!(names(&dir), left);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_computer_name_cannot_leave_the_folder() {
        assert_eq!(ending("../a\\b:c"), " Monk AI backup from abc.monk");
        assert_eq!(ending("//"), " Monk AI backup from computer.monk");
    }
}
