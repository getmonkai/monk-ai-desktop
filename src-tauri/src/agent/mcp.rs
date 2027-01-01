// Local MCP servers the user added (never the model): started as a program, spoken to over its input and output.
use std::path::PathBuf;

use serde_json::Value;

use super::Did;

pub struct Mcp {
    pub dir: PathBuf,
}
impl Mcp {
    pub fn new(dir: PathBuf) -> Mcp {
        Mcp { dir }
    }
    pub fn go(&self, _args: &Value, _stop: &dyn Fn() -> bool) -> Result<Did, String> {
        Err("Not built yet.".into())
    }
}
