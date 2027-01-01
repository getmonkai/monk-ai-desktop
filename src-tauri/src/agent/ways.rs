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
    fn quit(&self) {
        self.mcp.stop_all();
    }
}
