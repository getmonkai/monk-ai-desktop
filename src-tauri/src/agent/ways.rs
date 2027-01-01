// The ways into programs and sites, behind one door (Hands). Nothing here is about one certain program.
use std::path::Path;

use serde_json::Value;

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
}
