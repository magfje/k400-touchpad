//! `config.json` next to the exe. Edits are picked up automatically while running.

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// One finger sliding up/down along the right edge scrolls.
    pub edge_scroll: bool,
    /// Width of the right-edge scroll zone, in pad units (the pad is 3570 wide, ~19 units per mm).
    pub edge_scroll_width: f64,
    /// How far (pad units) a finger must move in the edge zone before deciding scroll vs. pointer.
    pub edge_decide_dist: f64,
}

impl Default for Config {
    fn default() -> Self {
        Config { edge_scroll: true, edge_scroll_width: 200.0, edge_decide_dist: 90.0 }
    }
}

/// Parse the config file; `None` if it is missing or invalid (e.g. half-saved by an editor).
pub fn load(path: &Path) -> Option<Config> {
    let text = fs::read_to_string(path).ok()?;
    match serde_json::from_str(&text) {
        Ok(c) => Some(c),
        Err(e) => {
            warn!("config.json is invalid ({e}); keeping previous settings");
            None
        }
    }
}

/// Load the config, writing the defaults first if the file does not exist yet.
pub fn load_or_create(path: &Path) -> Config {
    if !path.exists() {
        let c = Config::default();
        let _ = fs::write(path, serde_json::to_string_pretty(&c).unwrap_or_default() + "\n");
        return c;
    }
    load(path).unwrap_or_default()
}
