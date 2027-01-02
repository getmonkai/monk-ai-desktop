// The ways into programs and sites, behind one door (Hands). Nothing here is about one certain program.
use std::path::Path;

use serde_json::{Value, json};

use super::mcp::Mcp;
use super::site::Site;
use super::{Did, Hands, apps, commands};

pub struct Ways {
    pub mcp: Mcp,
    pub site: Site,
}

// Pictures of windows and from tools are only for the job that made them.
pub fn clear_pictures() {
    for f in std::fs::read_dir(std::env::temp_dir()).into_iter().flatten().flatten() {
        let n = f.file_name().to_string_lossy().to_string();
        if n.starts_with("monk-window-") || n.starts_with("monk-mcp-") {
            let _ = std::fs::remove_file(f.path());
        }
    }
}

impl Hands for Ways {
    fn facts(&self, action: &str, args: &mut Value) -> Result<Option<(String, String)>, String> {
        if action.starts_with("site.") {
            return self.site.facts(action, args).map(|()| None);
        }
        if action == "apps.list" { Ok(None) } else { apps::facts(action, args) }
    }
    fn host(&self) -> String {
        self.site.host()
    }
    fn go(&self, action: &str, args: &Value, folder: Option<&Path>, stop: &dyn Fn() -> bool) -> Result<Did, String> {
        match action.split('.').next().unwrap_or("") {
            "app" | "apps" => apps::go(action, args, stop),
            "site" => self.site.go(action, args, stop),
            "mcp" => self.mcp.go(args, stop),
            _ => commands::go(action, args, folder, stop),
        }
    }
    fn servers(&self, op: &str, a: &Value) -> Result<Value, String> {
        let s = |k: &str| a[k].as_str().unwrap_or("").to_string();
        Ok(match op {
            "servers" => json!(self.mcp.list()),
            "tools" => json!(self.mcp.tools()),
            "server.add" => {
                let args = serde_json::from_value(a["args"].clone()).unwrap_or_default();
                let env = a["env"].as_object().into_iter().flatten().map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_string())).collect();
                json!(self.mcp.add(&s("name"), &s("command"), args, env)?)
            }
            "server.remove" => json!(self.mcp.remove(&s("name"))?),
            _ => json!(self.mcp.switch(&s("name"), a["on"] == true)?),
        })
    }
    fn closed(&self, closed: &[String]) {
        *self.site.closed.lock().unwrap_or_else(|e| e.into_inner()) = closed.to_vec();
    }
    fn done(&self) -> String {
        let left = apps::close();
        self.site.rest();
        clear_pictures();
        if left.is_empty() { String::new() } else { format!("\n\nStill open in the background, maybe with changes that are not saved: {}. They close when Monk AI closes.", left.join(", ")) }
    }
    fn quit(&self) {
        self.mcp.stop_all();
    }
    fn wipe(&self) -> Result<(), String> {
        let site = self.site.wipe();
        for s in json!(self.mcp.list()).as_array().into_iter().flatten() {
            self.mcp.remove(s["name"].as_str().unwrap_or(""))?;
        }
        site
    }
}
