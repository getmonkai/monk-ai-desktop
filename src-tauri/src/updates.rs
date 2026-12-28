// Monk AI updates itself (owner, 2026-12-27): a new version is downloaded quietly and installed when the app next starts,
// so it never closes while someone uses it. Every package must carry our signature (tauri.conf.json, plugins.updater).
use std::path::{Path, PathBuf};
use std::time::Duration;

use tauri::AppHandle;
use tauri_plugin_updater::UpdaterExt;

// The release is written last, so a half-saved package is never found.
const RELEASE: &str = "release.json";
const PACKAGE: &str = "package.bin";

fn folder(data_dir: &Path) -> PathBuf {
    data_dir.join("update")
}

// A .deb belongs to the system's package manager and would ask for a password at start, so on Linux only the AppImage updates.
fn can_update() -> bool {
    !cfg!(debug_assertions) && (!cfg!(target_os = "linux") || std::env::var_os("APPIMAGE").is_some())
}

// The waiting package, taken out of the folder: one that cannot be installed is tried once, not at every start.
fn take(dir: &Path) -> Option<(serde_json::Value, Vec<u8>)> {
    let release = std::fs::read(dir.join(RELEASE)).ok().and_then(|b| serde_json::from_slice(&b).ok());
    let package = std::fs::read(dir.join(PACKAGE)).ok();
    if dir.exists() && std::fs::remove_dir_all(dir).is_err() {
        return None;
    }
    Some((release?, package?))
}

fn waiting(dir: &Path) -> Option<String> {
    let v: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join(RELEASE)).ok()?).ok()?;
    Some(v["version"].as_str()?.trim_start_matches('v').to_string())
}

// Before the window opens. On Windows the installer closes this app and starts the new one.
pub fn install_waiting(app: &AppHandle, data_dir: &Path) {
    if !can_update() {
        return;
    }
    let Some((release, package)) = take(&folder(data_dir)) else { return };
    let done = app.updater().and_then(|u| u.restore_update(release)).and_then(|u| match u {
        Some(u) => u.install(package).map(|_| true),
        None => Ok(false),
    });
    match done {
        Ok(true) => app.restart(),
        Ok(false) => {}
        Err(e) => eprintln!("update not installed: {e}"),
    }
}

// The window asks (Sidebar.tsx), so the call lands in the Privacy page's list. Answers with the bytes downloaded, 0 for none.
#[tauri::command]
pub async fn update_check(app: AppHandle, shared: tauri::State<'_, std::sync::Arc<crate::Shared>>) -> Result<u64, String> {
    static BUSY: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let Ok(_one) = BUSY.try_lock() else { return Ok(0) };
    if !can_update() {
        return Ok(0);
    }
    let say = |e: tauri_plugin_updater::Error| e.to_string();
    let dir = folder(&shared.data_dir);
    let Some(update) = app.updater_builder().timeout(Duration::from_secs(20)).build().map_err(say)?.check().await.map_err(say)? else { return Ok(0) };
    if waiting(&dir).as_deref() == Some(update.version.as_str()) {
        return Ok(0);
    }
    let package = update.download(|_, _| {}, || {}).await.map_err(say)?;
    let save = || {
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join(PACKAGE), &package)?;
        std::fs::write(dir.join(RELEASE), update.raw_json.to_string())
    };
    save().map_err(|e| e.to_string())?;
    Ok(package.len() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_waiting_package_is_taken_once_and_a_half_saved_one_never() {
        let d = std::env::temp_dir().join(format!("monk-update-{}", std::process::id()));
        assert!(take(&d).is_none());
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(PACKAGE), b"abc").unwrap();
        assert!(waiting(&d).is_none() && take(&d).is_none() && !d.exists());
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(PACKAGE), b"abc").unwrap();
        std::fs::write(d.join(RELEASE), br#"{"version":"1.2.3"}"#).unwrap();
        assert_eq!(waiting(&d).as_deref(), Some("1.2.3"));
        assert_eq!(take(&d).unwrap().1, b"abc");
        assert!(take(&d).is_none());
    }
}
