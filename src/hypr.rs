//! Hyprland's IPC socket: where the cursor is, the monitor whose outer side is the crossing edge, hiding and warping
//! the cursor. Requests are synchronous on Hyprland's side but cheap (a cursorpos round trip is ~0.1 ms).

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

use anyhow::{Context, Result, anyhow};
use serde_json::Value;

use crate::compositor::{Edge, Monitor, pick_edge_monitor};

pub struct Hypr {
    socket: PathBuf,
}

impl Hypr {
    pub fn new() -> Result<Hypr> {
        let runtime = std::env::var("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR not set")?;
        let sig = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").context("not running under Hyprland")?;
        Ok(Hypr {
            socket: PathBuf::from(runtime).join("hypr").join(sig).join(".socket.sock"),
        })
    }

    fn request(&self, req: &str) -> Result<String> {
        let mut s = UnixStream::connect(&self.socket).context("Hyprland socket")?;
        s.write_all(req.as_bytes())?;
        let mut out = String::new();
        s.read_to_string(&mut out)?;
        Ok(out)
    }

    pub fn cursor(&self) -> Result<(f64, f64)> {
        let v: Value = serde_json::from_str(&self.request("j/cursorpos")?)?;
        Ok((v["x"].as_f64().unwrap_or(0.0), v["y"].as_f64().unwrap_or(0.0)))
    }

    /// The outermost monitor towards `edge`; its outer side is where the phone sits.
    pub fn edge_monitor(&self, edge: Edge) -> Result<Monitor> {
        let v: Value = serde_json::from_str(&self.request("j/monitors")?)?;
        let mons: Vec<Monitor> = v
            .as_array()
            .ok_or_else(|| anyhow!("no monitors"))?
            .iter()
            .filter(|m| !m["disabled"].as_bool().unwrap_or(false))
            .map(|m| {
                let scale = m["scale"].as_f64().unwrap_or(1.0);
                let (pw, ph) = (m["width"].as_f64().unwrap_or(0.0), m["height"].as_f64().unwrap_or(0.0));
                let rotated = m["transform"].as_i64().unwrap_or(0) % 2 == 1;
                let (pw, ph) = if rotated { (ph, pw) } else { (pw, ph) };
                Monitor {
                    name: m["name"].as_str().unwrap_or("").to_string(),
                    x: m["x"].as_f64().unwrap_or(0.0),
                    y: m["y"].as_f64().unwrap_or(0.0),
                    w: (pw / scale).round(),
                    h: (ph / scale).round(),
                }
            })
            .collect();
        pick_edge_monitor(mons, edge)
    }

    pub fn set_cursor_hidden(&self, hidden: bool) {
        let _ = self.request(&format!("eval hl.config({{cursor={{invisible={hidden}}}}})"));
    }

    pub fn move_cursor(&self, x: f64, y: f64) {
        let _ = self.request(&format!(
            "dispatch hl.dsp.cursor.move({{x={}, y={}}})",
            x.round(),
            y.round()
        ));
    }
}
