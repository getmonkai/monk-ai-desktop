// Git, GitHub, a project own tests, and single commands.
use std::path::Path;

use serde_json::Value;

use super::Did;

pub fn go(_action: &str, _args: &Value, _folder: Option<&Path>, _stop: &dyn Fn() -> bool) -> Result<Did, String> {
    Err("Not built yet.".into())
}
