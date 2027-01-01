// Websites in a window that belongs to Monk AI, read as text. The user signs in there; a job never types a password.
use serde_json::Value;
use tauri::AppHandle;

use super::Did;

pub struct Site {
    pub app: AppHandle,
}
impl Site {
    pub fn new(app: AppHandle) -> Site {
        Site { app }
    }
    pub fn host(&self) -> String {
        String::new()
    }
    pub fn facts(&self, _action: &str, _args: &mut Value) -> Result<(), String> {
        Err("Not built yet.".into())
    }
    pub fn go(&self, _action: &str, _args: &Value, _stop: &dyn Fn() -> bool) -> Result<Did, String> {
        Err("Not built yet.".into())
    }
}
