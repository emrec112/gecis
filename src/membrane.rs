//! The edge as an elastic film. Pushing into it pinches it outward at the cursor (a funnel whose arms pull back into
//! the screen, so the cursor looks like it is stretching the film); breaking through snaps it back so it wobbles; the
//! side the cursor arrives on bulges in where it punched through and wobbles flat. One damped spring drives it all:
//! depth > 0 is the funnel, depth < 0 the bulge, so a wobble alternates between the two.
//!
//! The phone draws the same film (android/…/Gecis.kt); keep the two in step.

use crate::compositor::Edge;

/// How far into the screen the film itself can reach, px (the shockwave goes further).
const FILM_REACH: usize = 220;
const RING_SPEED: f32 = 900.0; // px/s

const FUNNEL_DEPTH: f32 = 78.0; // px the funnel's arms pull in at full pressure
const BULGE_DEPTH: f32 = 96.0; // px a full bulge reaches in
const BURST_KICK: f32 = -10.0; // depth/s given on breaking through: past zero into a bulge
const ARRIVE_KICK: f32 = -8.0;
const FLASH_S: f32 = 0.55;

#[derive(Clone, Copy)]
struct Rgb(f32, f32, f32);

const YELLOW: Rgb = Rgb(0xf7 as f32 / 255.0, 0xe1 as f32 / 255.0, 0x60 as f32 / 255.0);
const GREEN: Rgb = Rgb(0x16 as f32 / 255.0, 0xfa as f32 / 255.0, 0x66 as f32 / 255.0);
const RED: Rgb = Rgb(0xf3 as f32 / 255.0, 0x8b as f32 / 255.0, 0xa8 as f32 / 255.0);
const WHITE: Rgb = Rgb(1.0, 1.0, 1.0);

fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    Rgb(a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t, a.2 + (b.2 - a.2) * t)
}

fn smoothstep(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[derive(Default)]
pub struct Membrane {
    y: f32,
    depth: f32,
    vel: f32,
    target: f32,
    pushing: bool,
    blocked: bool,
    flash: Option<f32>, // seconds since the break-through
    clock: f32,
}

impl Membrane {
    /// The cursor pushes at `y` with pressure `p` (0 = let go). `blocked`: there is nowhere to go (no phone).
    pub fn push(&mut self, y: f32, p: f32, blocked: bool) {
        if p > 0.0 {
            self.y = y;
        }
        self.target = p.clamp(0.0, 1.0);
        self.pushing = p > 0.0;
        self.blocked = blocked;
    }

    pub fn burst(&mut self, y: f32) {
        self.y = y;
        self.target = 0.0;
        self.pushing = false;
        self.blocked = false;
        self.vel = BURST_KICK;
        self.flash = Some(0.0);
    }

    pub fn arrive(&mut self, y: f32) {
        self.y = y;
        self.depth = 0.0;
        self.target = 0.0;
        self.pushing = false;
        self.blocked = false;
        self.vel = ARRIVE_KICK;
        self.flash = Some(0.0);
    }

    pub fn step(&mut self, dt: f32) {
        let dt = dt.min(0.05);
        self.clock += dt;
        // while pushed it follows the finger; let go, it rings
        let (k, zeta) = if self.pushing { (900.0f32, 1.0f32) } else { (170.0, 0.2) };
        let w = k.sqrt();
        let steps = (dt / 0.002).ceil().max(1.0) as usize;
        let h = dt / steps as f32;
        for _ in 0..steps {
            let a = -k * (self.depth - self.target) - 2.0 * zeta * w * self.vel;
            self.vel += a * h;
            self.depth += self.vel * h;
        }
        if let Some(t) = &mut self.flash {
            *t += dt;
            if *t > FLASH_S {
                self.flash = None;
            }
        }
    }

    pub fn idle(&self) -> bool {
        !self.pushing && self.depth.abs() < 0.004 && self.vel.abs() < 0.03 && self.flash.is_none()
    }

    fn spread(&self) -> f32 {
        if self.depth >= 0.0 {
            46.0 + 120.0 * self.depth
        } else {
            34.0 + 70.0 * -self.depth
        }
    }

    /// How far in from the edge the film is, `dy` px from the centre.
    fn offset(&self, dy: f32) -> f32 {
        let s = self.spread();
        let u = dy / s;
        let u2 = u * u;
        let mut off = if self.depth >= 0.0 {
            FUNNEL_DEPTH * self.depth * u2 * (1.0 - u2).exp()
        } else {
            BULGE_DEPTH * -self.depth * (-1.3 * u2).exp()
        };
        if self.pushing && self.target > 0.7 {
            // strained: it shivers
            let strain = (self.target - 0.7) / 0.3;
            off += (self.clock * 70.0 + u * 4.0).sin() * 1.6 * strain * (-u2 / 3.0).exp();
        }
        off.max(0.0)
    }

    /// Paints the film along `edge` of a premultiplied ARGB8888 buffer. The whole buffer is overwritten. Worked out
    /// in (along the edge, in from it) and mapped to pixels at the end.
    pub fn render(&self, canvas: &mut [u8], width: u32, height: u32, edge: Edge) {
        canvas.fill(0);
        let (width, height) = (width as usize, height as usize);
        // `h`: the edge's length, `w`: how far in the buffer goes
        let (w, h) = if edge.sideways() {
            (width, height)
        } else {
            (height, width)
        };
        let pixel = |along: usize, e: usize| match edge {
            Edge::Left => along * width + e,
            Edge::Right => along * width + width - 1 - e,
            Edge::Top => e * width + along,
            Edge::Bottom => (height - 1 - e) * width + along,
        };
        let amount = (self.depth.abs() * 5.0).min(1.0);
        let s = self.spread();
        let base = if self.blocked { RED } else { YELLOW };
        let heat = if self.depth > 0.0 {
            self.depth.min(1.0).powi(3)
        } else {
            0.0
        };
        let flash = self.flash.map(|t| (t / FLASH_S, (1.0 - t / FLASH_S).powi(2)));

        let band = if amount > 0.0 { (s * 4.0) as i32 } else { 0 };
        let ring_radius = flash.map(|(t, _)| 30.0 + RING_SPEED * t);
        let ring_reach = ring_radius.map_or(0, |r| r as i32 + 24);
        let reach = band.max(ring_reach);
        let y0 = (self.y as i32 - reach).max(0) as usize;
        let y1 = ((self.y as i32 + reach).max(0) as usize).min(h);

        for row in y0..y1 {
            let dy = row as f32 + 0.5 - self.y;
            let u = dy / s;
            let off = self.offset(dy);
            let slope = (self.offset(dy + 1.0) - self.offset(dy - 1.0)) / 2.0;
            let norm = (1.0 + slope * slope).sqrt();
            let envelope = (-u * u / 6.0).exp() * amount;
            let along = smoothstep(u.abs() / 2.2);
            let line_rgb = mix(mix(base, GREEN, along), WHITE, heat * (-u * u * 3.0).exp());
            let fill_rgb = mix(base, GREEN, 0.4 + 0.6 * along);
            // only as far in as something is lit on this row
            let film_cols = if envelope > 0.004 { FILM_REACH } else { 0 };
            let ring_cols = ring_radius.map_or(0, |r| {
                let outer = r + 24.0;
                if dy.abs() < outer {
                    (outer * outer - dy * dy).sqrt() as usize + 1
                } else {
                    0
                }
            });
            let ring_inner = ring_radius.map_or(0.0, |r| {
                let inner = r - 24.0;
                if inner > dy.abs() {
                    (inner * inner - dy * dy).sqrt()
                } else {
                    0.0
                }
            });
            for e in 0..film_cols
                .max(ring_cols)
                .max(if flash.is_some() { 160 } else { 0 })
                .min(w)
            {
                let ef = e as f32 + 0.5;
                let mut r = 0.0f32;
                let mut g = 0.0f32;
                let mut b = 0.0f32;
                let mut a = 0.0f32;
                let mut add = |c: Rgb, alpha: f32| {
                    // "over" with premultiplied colour
                    let alpha = alpha.clamp(0.0, 1.0);
                    r = c.0 * alpha + r * (1.0 - alpha);
                    g = c.1 * alpha + g * (1.0 - alpha);
                    b = c.2 * alpha + b * (1.0 - alpha);
                    a = alpha + a * (1.0 - alpha);
                };
                if envelope > 0.004 {
                    if ef < off {
                        // the stretched film between the edge and its rim: thicker towards the rim
                        let t = ef / off.max(1.0);
                        add(fill_rgb, envelope * (0.06 + 0.22 * t * t));
                    }
                    let dist = (ef - off).abs() / norm;
                    if dist < 40.0 {
                        let halo = (-dist / 9.0).exp() * 0.42;
                        let core = (-dist * dist / 2.4).exp() * 0.95;
                        add(line_rgb, envelope * halo);
                        add(line_rgb, envelope * core);
                    }
                }
                if let (Some((_, fade)), Some(radius)) = (flash, ring_radius) {
                    // a ring thrown off the break point
                    let d = ((ef * ef + dy * dy).sqrt() - radius).abs();
                    if ef >= ring_inner - 1.0 && d < 24.0 {
                        let ring = (-d * d / 18.0).exp() * 0.8 + (-d / 8.0).exp() * 0.25;
                        add(mix(YELLOW, WHITE, 0.5), ring * fade);
                    }
                    let r2 = ef * ef + dy * dy;
                    if r2 < 160.0 * 160.0 {
                        add(WHITE, (-r2 / (2.0 * 40.0f32.powi(2))).exp() * fade * 0.7);
                    }
                }
                if a <= 0.002 {
                    continue;
                }
                let i = pixel(row, e) * 4;
                let px = &mut canvas[i..i + 4];
                px[0] = (b * 255.0) as u8;
                px[1] = (g * 255.0) as u8;
                px[2] = (r * 255.0) as u8;
                px[3] = (a * 255.0) as u8;
            }
        }
    }
}

#[cfg(test)]
mod preview {
    use super::*;

    #[test]
    #[ignore]
    fn frames() {
        let dir = std::env::var("PREVIEW").unwrap();
        let (w, h) = (900u32, 600u32);
        let mut canvas = vec![0u8; (w * h * 4) as usize];
        let mut save = |name: &str, f: &Membrane| {
            f.render(&mut canvas, w, h, Edge::Right);
            let mut ppm = format!("P6 {w} {h} 255\n").into_bytes();
            for px in canvas.chunks(4) {
                // over a dark grey background
                let a = px[3] as f32 / 255.0;
                for c in [px[2], px[1], px[0]] {
                    ppm.push((c as f32 + 40.0 * (1.0 - a)) as u8);
                }
            }
            std::fs::write(format!("{dir}/{name}.ppm"), ppm).unwrap();
        };
        for p in [0.3, 0.7, 1.0] {
            let mut f = Membrane::default();
            f.push(300.0, p, false);
            for _ in 0..60 {
                f.step(1.0 / 60.0);
            }
            save(&format!("push{p}"), &f);
        }
        let mut f = Membrane::default();
        f.push(300.0, 1.0, false);
        for _ in 0..60 {
            f.step(1.0 / 60.0);
        }
        f.burst(300.0);
        for i in 1..=24 {
            f.step(1.0 / 60.0);
            if i % 4 == 0 {
                save(&format!("burst{i:02}"), &f);
            }
        }
        let mut top = vec![0u8; (w * h * 4) as usize];
        let mut f = Membrane::default();
        f.push(450.0, 1.0, false);
        for _ in 0..60 {
            f.step(1.0 / 60.0);
        }
        f.render(&mut top, w, h, Edge::Top);
        let mut ppm = format!("P6 {w} {h} 255\n").into_bytes();
        for px in top.chunks(4) {
            let a = px[3] as f32 / 255.0;
            for c in [px[2], px[1], px[0]] {
                ppm.push((c as f32 + 40.0 * (1.0 - a)) as u8);
            }
        }
        std::fs::write(format!("{dir}/top.ppm"), ppm).unwrap();
        let mut f = Membrane::default();
        f.arrive(300.0);
        for i in 1..=16 {
            f.step(1.0 / 60.0);
            if i % 4 == 0 {
                save(&format!("arrive{i:02}"), &f);
            }
        }
    }
}
