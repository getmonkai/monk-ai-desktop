// Monk AI updates itself (owner, 2026-12-27): a new version is downloaded quietly and installed when the app next starts.
// It starts again for that when "Restart to update" is clicked, or by itself while the window is closed and nothing is
// going on (owner, 2026-12-28), so it never closes while someone uses it. Every package must carry our signature (tauri.conf.json, plugins.updater).
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering::SeqCst};
use std::time::Duration;

use tauri::{AppHandle, Manager};
use tauri_plugin_updater::UpdaterExt;

// The release is written last, so a half-saved package is never found.
const RELEASE: &str = "release.json";
const PACKAGE: &str = "package.bin";

// How the app comes back after an update: "tray" or "window". It counts for a few minutes, so a failed install does not
// hide the window of a later start.
const REOPEN: &str = "reopen";
// The version that installed itself once. It is not tried again, or a broken package would restart the app over and over.
const TRIED: &str = "update-tried";
const QUIET_MS: i64 = if option_env!("MONK_TEST_BUILD").is_some() { 15_000 } else { 10 * 60_000 };
// The installer gives up on a full disk, and then nothing would start Monk AI again.
const ROOM: u64 = 1_000_000_000;

static WORKING: AtomicUsize = AtomicUsize::new(0);
static LAST_USE: AtomicI64 = AtomicI64::new(0);
// "Stop model" was chosen to free the memory; a restart would load the model again.
pub static STOPPED: AtomicBool = AtomicBool::new(false);

// Held while something runs that a restart would cut off: a reply, a download, speech, a request from the phone.
pub struct Work(());
pub fn work() -> Work {
    WORKING.fetch_add(1, SeqCst);
    Work(())
}
impl Drop for Work {
    fn drop(&mut self) {
        used();
        WORKING.fetch_sub(1, SeqCst);
    }
}
pub fn used() {
    LAST_USE.store(crate::now_ms(), SeqCst);
}

struct Now {
    window_open: bool,
    working: usize,
    quiet_ms: i64,
    stopped: bool,
    tried: bool,
    free: u64,
}
fn may_install_alone(n: &Now) -> bool {
    !n.window_open && n.working == 0 && n.quiet_ms >= QUIET_MS && !n.stopped && !n.tried && n.free >= ROOM
}

fn free_space(dir: &Path) -> u64 {
    let disks = sysinfo::Disks::new_with_refreshed_list();
    disks.iter().filter(|d| dir.starts_with(d.mount_point())).max_by_key(|d| d.mount_point().as_os_str().len()).map_or(0, |d| d.available_space())
}

fn reopen(data_dir: &Path) -> Option<String> {
    let f = data_dir.join(REOPEN);
    let fresh = std::fs::metadata(&f).and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|e| e < Duration::from_secs(300)));
    std::fs::read_to_string(f).ok().filter(|_| fresh)
}

// Whether this start stays in the tray. Asked once, after install_waiting, so it is still there for the new version.
pub fn starts_hidden(data_dir: &Path, asked: bool) -> bool {
    let hidden = reopen(data_dir).map_or(asked, |v| v == "tray");
    let _ = std::fs::remove_file(data_dir.join(REOPEN));
    hidden
}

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
    let builder = app.updater_builder();
    // Nobody asked for it right now, so Windows shows no progress window either.
    #[cfg(windows)]
    let builder = if reopen(data_dir).as_deref() == Some("tray") { builder.installer_arg("/S") } else { builder };
    let done = builder.build().and_then(|u| u.restore_update(release)).and_then(|u| match u {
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

// The version that is downloaded and waits for a restart.
#[tauri::command]
pub fn update_waiting(shared: tauri::State<'_, std::sync::Arc<crate::Shared>>) -> Option<String> {
    waiting(&folder(&shared.data_dir))
}

// Starts Monk AI again to install the waiting version. alone: nobody clicked. Answers false when now is not the moment.
#[tauri::command(async)]
pub fn update_install(app: AppHandle, shared: tauri::State<'_, std::sync::Arc<crate::Shared>>, alone: bool) -> Result<bool, String> {
    let dir = &shared.data_dir;
    let Some(version) = waiting(&folder(dir)) else { return Ok(false) };
    if alone {
        // The .msi asks for an administrator, so that one waits for the next start or a click.
        #[cfg(windows)]
        if matches!(tauri::utils::platform::bundle_type(), Some(tauri::utils::config::BundleType::Msi)) {
            return Ok(false);
        }
        let now = Now {
            window_open: app.get_webview_window("main").is_none_or(|w| w.is_visible().unwrap_or(true)),
            working: WORKING.load(SeqCst),
            quiet_ms: crate::now_ms() - LAST_USE.load(SeqCst),
            stopped: STOPPED.load(SeqCst),
            tried: std::fs::read_to_string(dir.join(TRIED)).is_ok_and(|v| v == version),
            free: free_space(dir),
        };
        if !may_install_alone(&now) {
            return Ok(false);
        }
        // Not written down means it could be tried without end.
        std::fs::write(dir.join(TRIED), &version).map_err(|e| e.to_string())?;
    } else if WORKING.load(SeqCst) > 0 {
        return Ok(false);
    }
    std::fs::write(dir.join(REOPEN), if alone { "tray" } else { "window" }).map_err(|e| e.to_string())?;
    // Goes through the normal exit, which stops the model server.
    app.request_restart();
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installs_alone_only_when_nothing_is_going_on() {
        let idle = || Now { window_open: false, working: 0, quiet_ms: QUIET_MS, stopped: false, tried: false, free: ROOM };
        assert!(may_install_alone(&idle()));
        assert!(!may_install_alone(&Now { window_open: true, ..idle() }));
        assert!(!may_install_alone(&Now { working: 1, ..idle() }));
        assert!(!may_install_alone(&Now { quiet_ms: QUIET_MS - 1, ..idle() }));
        assert!(!may_install_alone(&Now { stopped: true, ..idle() }));
        assert!(!may_install_alone(&Now { tried: true, ..idle() }));
        assert!(!may_install_alone(&Now { free: ROOM - 1, ..idle() }));
    }

    #[test]
    fn comes_back_where_it_was_once() {
        let d = std::env::temp_dir().join(format!("monk-reopen-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        assert!(starts_hidden(&d, true) && !starts_hidden(&d, false));
        std::fs::write(d.join(REOPEN), "window").unwrap();
        assert!(!starts_hidden(&d, true) && starts_hidden(&d, true));
        std::fs::write(d.join(REOPEN), "tray").unwrap();
        assert!(starts_hidden(&d, false) && !starts_hidden(&d, false));
        std::fs::remove_dir_all(d).unwrap();
    }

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
