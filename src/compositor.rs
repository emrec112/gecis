//! Compositor abstraction: screen edges, monitors, cursor querying, hiding and warping for Hyprland and Niri.

use anyhow::{Result, bail};

use crate::hypr::Hypr;
use crate::niri::Niri;
use crate::overlay;

/// A side of a screen: where the phone is, seen from the computer's screen, or which of the phone's edges faces it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

impl Edge {
    pub fn parse(s: &str) -> Option<Edge> {
        Some(match s {
            "left" => Edge::Left,
            "right" => Edge::Right,
            "top" => Edge::Top,
            "bottom" => Edge::Bottom,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Edge::Left => "left",
            Edge::Right => "right",
            Edge::Top => "top",
            Edge::Bottom => "bottom",
        }
    }

    pub fn opposite(self) -> Edge {
        match self {
            Edge::Left => Edge::Right,
            Edge::Right => Edge::Left,
            Edge::Top => Edge::Bottom,
            Edge::Bottom => Edge::Top,
        }
    }

    /// A left or right edge: pushed sideways, runs vertically.
    pub fn sideways(self) -> bool {
        matches!(self, Edge::Left | Edge::Right)
    }

    /// +1 when moving towards the edge is positive along its axis (x for sideways edges, y otherwise).
    pub fn sign(self) -> f64 {
        match self {
            Edge::Left | Edge::Top => -1.0,
            Edge::Right | Edge::Bottom => 1.0,
        }
    }

    /// The component of a movement that goes towards this edge.
    pub fn into(self, dx: f64, dy: f64) -> f64 {
        (if self.sideways() { dx } else { dy }) * self.sign()
    }
}

/// The monitor on the crossing side, in layout coordinates (logical pixels).
#[derive(Clone, Debug)]
pub struct Monitor {
    pub name: String,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Monitor {
    /// How long `edge` is.
    pub fn length(&self, edge: Edge) -> f64 {
        if edge.sideways() { self.h } else { self.w }
    }

    /// Where along `edge` the point (x, y) is, if it is on that edge.
    pub fn on_edge(&self, edge: Edge, x: f64, y: f64) -> Option<f64> {
        let inside = x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h;
        let on = match edge {
            Edge::Left => x <= self.x + 0.5,
            Edge::Right => x >= self.x + self.w - 1.5,
            Edge::Top => y <= self.y + 0.5,
            Edge::Bottom => y >= self.y + self.h - 1.5,
        };
        (inside && on).then(|| if edge.sideways() { y - self.y } else { x - self.x })
    }

    /// The point just inside `edge`, `along` it.
    pub fn just_inside(&self, edge: Edge, along: f64) -> (f64, f64) {
        let along = along.clamp(0.0, self.length(edge) - 1.0);
        match edge {
            Edge::Left => (self.x + 2.0, self.y + along),
            Edge::Right => (self.x + self.w - 3.0, self.y + along),
            Edge::Top => (self.x + along, self.y + 2.0),
            Edge::Bottom => (self.x + along, self.y + self.h - 3.0),
        }
    }
}

/// The outermost monitor towards `edge`; its outer side is where the phone sits.
pub fn pick_edge_monitor(mons: Vec<Monitor>, edge: Edge) -> Result<Monitor> {
    let key = |m: &Monitor| match edge {
        Edge::Left => -m.x,
        Edge::Right => m.x + m.w,
        Edge::Top => -m.y,
        Edge::Bottom => m.y + m.h,
    };
    mons.into_iter()
        .max_by(|a, b| key(a).total_cmp(&key(b)))
        .ok_or_else(|| anyhow::anyhow!("no monitors"))
}

pub enum Compositor {
    Hypr(Hypr),
    Niri(Niri),
}

impl Compositor {
    pub fn new() -> Result<Self> {
        let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default().to_lowercase();
        let has_niri = std::env::var_os("NIRI_SOCKET").is_some();
        let has_hypr = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some();

        if desktop.contains("hyprland") && has_hypr {
            return Ok(Self::Hypr(Hypr::new()?));
        }
        if (desktop.contains("niri") && has_niri) || (has_niri && !has_hypr) {
            return Ok(Self::Niri(Niri::new()?));
        }
        if has_hypr {
            return Ok(Self::Hypr(Hypr::new()?));
        }
        bail!("not running under Niri or Hyprland (neither NIRI_SOCKET nor HYPRLAND_INSTANCE_SIGNATURE is set)")
    }

    pub fn edge_monitor(&self, edge: Edge) -> Result<Monitor> {
        match self {
            Self::Hypr(h) => h.edge_monitor(edge),
            Self::Niri(n) => n.edge_monitor(edge),
        }
    }

    pub fn cursor(&self) -> Result<(f64, f64)> {
        match self {
            Self::Hypr(h) => h.cursor(),
            Self::Niri(n) => n.cursor(),
        }
    }

    pub fn set_cursor_hidden(&self, hidden: bool, overlay: Option<&overlay::Sender>) {
        match self {
            Self::Hypr(h) => h.set_cursor_hidden(hidden),
            Self::Niri(_) => {
                if let Some(tx) = overlay {
                    let _ = tx.send(overlay::Msg::HideCursor(hidden));
                }
            }
        }
    }

    pub fn move_cursor(&self, x: f64, y: f64, overlay: &overlay::Sender) {
        match self {
            Self::Hypr(h) => h.move_cursor(x, y),
            Self::Niri(n) => {
                let bounds = n.bounds();
                let _ = overlay.send(overlay::Msg::WarpCursor { x, y, bounds });
            }
        }
    }
}
