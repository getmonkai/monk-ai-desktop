// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    // The part that works on the hidden desktop (agent/space.rs), or that watches the programs of the jobs on a Mac (agent/mac.rs). Before anything else of the app starts.
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    if std::env::args().nth(1).as_deref() == Some(desktop_lib::AGENT_SPACE) {
        return desktop_lib::agent_space();
    }
    desktop_lib::run()
}
