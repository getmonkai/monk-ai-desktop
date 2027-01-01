// Programs through the system list of windows, buttons and fields.
use serde_json::Value;

use super::Did;

pub fn facts(_action: &str, _args: &mut Value) -> Result<Option<(String, String)>, String> {
    Err("Not built yet.".into())
}
pub fn go(_action: &str, _args: &Value, _stop: &dyn Fn() -> bool) -> Result<Did, String> {
    Err("Not built yet.".into())
}
