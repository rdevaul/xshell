//! A golden spiral galaxy after Andromeda (M31), in true 3D, drawn behind
//! the mark once a model answers: a thin disc of stars on tightly wound
//! arms, a fat bulge, a dust lane on the near side and the companions M32
//! and M110. It grows from the core outward and turns once every two
//! minutes.

use super::logo::{Px, Rng, hash, lerp, palette};
use std::f32::consts::TAU;

/// Pixels across and down, as for the mark.
pub const W: usize = 64;
pub const H: usize = 24;

const ARMS: usize = 2;
const LEVEL: f32 = 0.62;
const INCLINATION: f32 = 65.0 * std::f32::consts::PI / 180.0;
const POSITION_ANGLE: f32 = -24.0 * std::f32::consts::PI / 180.0;

struct Star {
    x: f32,
    y: f32,
    z: f32,
    radius: f32,
    brightness: f32,
    bulge: bool,
    tint: Option<f32>,
}

/// Orange (xterm 208) in the arms, gold (214) in the bulge.
const ORANGE: [f32; 3] = [255.0, 135.0, 0.0];
const GOLD: [f32; 3] = [255.0, 175.0, 0.0];
/// The glow behind the core: mostly dim white, a few duller gold (136).
const GLOW_WHITE: [f32; 3] = [250.0, 248.0, 242.0];
const GLOW_GOLD: [f32; 3] = [175.0, 135.0, 0.0];

struct Companion {
    x: f32,
    y: f32,
    brightness: f32,
}

pub struct Galaxy {
    stars: Vec<Star>,
    companions: Vec<Companion>,
    now: f32,
    frame: usize,
    /// When growth started, if it has.
    grow_from: Option<f32>,
    fading: Option<(f32, f32)>,
    still: bool,
}

impl Galaxy {
    pub fn new(still: bool) -> Self {
        let mut rng = Rng::new(0x0a11ce55);
        let gauss = |rng: &mut Rng| {
            (-2.0 * (1.0 - rng.next() * 0.999_999).ln()).sqrt() * (TAU * rng.next()).cos()
        };
        let mut stars = Vec::with_capacity(1300);
        // A sparse bulge, so the core reads as stars rather than a blob.
        for _ in 0..190 {
            let (x, y, z) = (
                gauss(&mut rng) * 0.11,
                gauss(&mut rng) * 0.11,
                gauss(&mut rng) * 0.075,
            );
            stars.push(Star {
                x,
                y,
                z,
                radius: (x * x + y * y + z * z).sqrt(),
                brightness: 0.4 + 0.35 * rng.next(),
                bulge: true,
                tint: None,
            });
        }
        let pitch = 11.0f32.to_radians();
        let r0 = 0.12;
        for i in 0..720 {
            let r = r0 + (-(1.0 - rng.next() * 0.96).ln() * 0.27).min(0.88);
            let field = rng.next() < 0.2;
            let spur = !field && rng.next() < 0.15;
            let arm = (i % ARMS) as f32 * TAU / ARMS as f32
                + if spur {
                    std::f32::consts::PI / ARMS as f32 * 0.55
                } else {
                    0.0
                };
            let theta = if field {
                rng.next() * TAU
            } else {
                arm + (r / r0).ln() / pitch.tan() + gauss(&mut rng) * 0.16 * (0.5 + r)
            };
            let brightness = if field {
                0.1 + 0.22 * rng.next()
            } else if spur {
                0.14 + 0.2 * rng.next()
            } else {
                0.22 + 0.45 * rng.next().powi(2)
            };
            let tint = (!field && !spur && r > 0.32 && rng.next() < 0.02).then(|| rng.next());
            stars.push(Star {
                x: r * theta.cos(),
                y: r * theta.sin(),
                z: gauss(&mut rng) * 0.018,
                radius: r,
                brightness,
                bulge: false,
                tint,
            });
        }
        let mut companions = Vec::new();
        for (cx, cy, n, sx, sy, b) in [
            (0.1, -0.25, 22, 0.016, 0.014, 0.75),
            (-0.46, 0.36, 34, 0.06, 0.035, 0.3),
        ] {
            for _ in 0..n {
                companions.push(Companion {
                    x: cx + gauss(&mut rng) * sx,
                    y: cy + gauss(&mut rng) * sy,
                    brightness: b * (0.6 + 0.4 * rng.next()),
                });
            }
        }
        Self {
            stars,
            companions,
            now: 0.0,
            frame: 0,
            grow_from: None,
            fading: None,
            still,
        }
    }

    pub fn tick(&mut self, dt: f32) {
        self.now += dt;
        self.frame = self.frame.wrapping_add(1);
    }

    /// Start growing, if not already grown or growing.
    pub fn grow(&mut self) {
        if self.grow_from.is_none() || self.fading.is_some() {
            self.grow_from = Some(self.now);
            self.fading = None;
        }
    }

    /// Fade out from where it is.
    pub fn fade(&mut self) {
        if self.grow_from.is_some() && self.fading.is_none() {
            self.fading = Some((self.now, self.growth()));
        }
    }

    pub fn visible(&self) -> bool {
        self.growth() > 0.0
    }

    /// How much the galaxy veils the mark, 0–1: as it grows in it sits in
    /// front of the mark, then fades back behind it over a few seconds.
    pub fn veil(&self) -> f32 {
        if self.still || self.fading.is_some() {
            return 0.0;
        }
        let Some(start) = self.grow_from else {
            return 0.0;
        };
        let t = ((self.now - start - 1.2) / 3.0).clamp(0.0, 1.0);
        let fade = 1.0 - t * t * (3.0 - 2.0 * t);
        0.75 * fade * self.growth().min(1.0)
    }

    fn growth(&self) -> f32 {
        let ease = |x: f32| {
            let x = x.clamp(0.0, 1.0);
            x * x * (3.0 - 2.0 * x)
        };
        let Some(start) = self.grow_from else {
            return 0.0;
        };
        if let Some((at, from)) = self.fading {
            return from * (1.0 - ease((self.now - at) / 1.6));
        }
        if self.still {
            return 1.0;
        }
        ease((self.now - start - 0.3) / 3.0)
    }

    fn project(&self, x: f32, y: f32, z: f32, spin: f32) -> (f32, f32, f32) {
        let (ss, cs) = spin.sin_cos();
        let (si, ci) = INCLINATION.sin_cos();
        let (sp, cp) = POSITION_ANGLE.sin_cos();
        let xs = x * cs - y * ss;
        let ys = x * ss + y * cs;
        let sy = ys * ci - z * si;
        let depth = ys * si + z * ci;
        (xs * cp - sy * sp, xs * sp + sy * cp, depth)
    }

    /// `W` × `H` pixels; `None` where the sky is dark.
    #[cfg(test)]
    pub fn draw(&self) -> Vec<Px> {
        self.draw_with_front().0
    }

    /// The pixels, and which of them are coloured specks on the near side,
    /// in front of the mark: they pass in front of the x and behind it.
    pub fn draw_with_front(&self) -> (Vec<Px>, Vec<bool>) {
        let mut front = vec![false; W * H];
        let px = self.draw_pixels(&mut front);
        (px, front)
    }

    fn draw_pixels(&self, front: &mut [bool]) -> Vec<Px> {
        let mut px = vec![None; W * H];
        let g = self.growth();
        if g <= 0.0 {
            return px;
        }
        let spin = if self.still {
            0.4
        } else {
            self.now / 120.0 * TAU
        };
        let n = W * H;
        let mut light = vec![0.0f32; n];
        let mut warm = vec![0.0f32; n];
        let mut absorb = vec![0.0f32; n];
        // How strongly the core glows at each pixel.
        let mut glow = vec![0.0f32; n];
        let mut tint: Vec<Option<f32>> = vec![None; n];
        let radius = W as f32 * 0.5 * 0.9;
        let (cx, cy) = (W as f32 / 2.0, H as f32 / 2.0);
        let put = |x: f32, y: f32| -> Option<usize> {
            let (px, py) = (cx + x * radius, cy + y * radius);
            (px >= 0.0 && py >= 0.0 && px < W as f32 && py < H as f32)
                .then(|| py as usize * W + px as usize)
        };
        for (i, star) in self.stars.iter().enumerate() {
            let shown = ((g * 1.1 - star.radius) / 0.12).clamp(0.0, 1.0);
            if shown <= 0.0 {
                continue;
            }
            let (x, y, depth) = self.project(star.x, star.y, star.z, spin);
            let Some(at) = put(x, y) else { continue };
            // Only the coloured specks orbit in front of the mark; the rest
            // of the galaxy stays behind it.
            if star.tint.is_some() && depth > 0.0 {
                front[at] = true;
            }
            let twinkle = if (i * 31 + self.frame / 3 * 7).is_multiple_of(29) {
                0.55
            } else {
                1.0
            };
            let l = shown * star.brightness * twinkle;
            light[at] += l;
            if star.bulge {
                warm[at] += l;
            }
            if star.tint.is_some() {
                tint[at] = star.tint;
            }
        }
        let companions = ((g - 0.6) / 0.3).clamp(0.0, 1.0);
        let (sp, cp) = POSITION_ANGLE.sin_cos();
        if companions > 0.0 {
            for companion in &self.companions {
                let (x, y) = (
                    companion.x * cp - companion.y * sp,
                    companion.x * sp + companion.y * cp,
                );
                if let Some(at) = put(x, y) {
                    light[at] += companion.brightness * companions;
                    warm[at] += companion.brightness * companions * 0.6;
                }
            }
        }
        let bulge = (g * 3.0).min(1.0);
        for y in 0..H {
            for x in 0..W {
                let dx = (x as f32 + 0.5 - cx) / radius;
                let dy = (y as f32 + 0.5 - cy) / radius;
                let u = dx * cp + dy * sp;
                let v = -dx * sp + dy * cp;
                let q = u * u / (0.15 * 0.15) + v * v / (0.075 * 0.075);
                if q < 9.0 {
                    let add = 0.32 * bulge * (-q).exp();
                    light[y * W + x] += add;
                    warm[y * W + x] += add;
                }
                // A wider, fainter halo for the background glow.
                glow[y * W + x] = bulge * (-q / 4.0).exp();
            }
        }
        for k in 0..260 {
            let a = k as f32 / 260.0 * TAU;
            for ring in [0.29, 0.325] {
                let (x, y, depth) = self.project(ring * a.cos(), ring * a.sin(), 0.0, 0.0);
                if depth <= 0.02 {
                    continue;
                }
                if let Some(at) = put(x, y) {
                    absorb[at] = absorb[at].max(0.6 * bulge);
                }
            }
        }
        for i in 0..n {
            let (x, y) = (i % W, i / W);
            let edge = ((y.min(H - 1 - y) as f32 + 0.5) / 3.0).min(1.0)
                * ((x.min(W - 1 - x) as f32 + 0.5) / 3.0).min(1.0);
            let l = light[i].min(1.0) * (1.0 - absorb[i]) * LEVEL * edge;
            // Dim stars are dropped, so the disc reads as stars, not a haze.
            if l < 0.1 {
                // The background glow: scattered dim pixels around the core,
                // dense at the middle and thinning outward, mostly white with
                // a few duller gold. They hold still, with a slow twinkle.
                let strength = glow[i] * (1.0 - absorb[i] * 0.5);
                let roll = (hash(x as i32, y as i32, 77) % 1000) as f32 / 1000.0;
                if strength > 0.05 && roll < (strength * 1.15).min(0.9) {
                    let twinkle =
                        if hash(x as i32, y as i32, (self.now * 1.5) as i32).is_multiple_of(9) {
                            0.7
                        } else {
                            1.0
                        };
                    let shade = if hash(x as i32, y as i32, 31) % 100 < 18 {
                        GLOW_GOLD
                    } else {
                        GLOW_WHITE
                    };
                    let level = (0.28 + 0.72 * strength.powf(0.8)).min(1.0) * twinkle;
                    px[i] = Some(shade.map(|channel| channel * level));
                }
                continue;
            }
            let w = if light[i] > 0.0 {
                (warm[i] / light[i]).min(1.0)
            } else {
                0.0
            };
            let colour = match tint[i] {
                Some(t) if w < 0.3 => lerp(
                    palette(t + self.now / 24.0),
                    [0.0; 3],
                    1.0 - (l * 1.6).min(1.0),
                ),
                // Gold: orange in the arms, gold in the bulge. Brightness
                // scales it without washing it out.
                // The core glows white: stars blend toward white, and
                // brighten, the nearer they are to the middle.
                _ => {
                    let core = (glow[i].powf(1.2) * 1.25).min(1.0);
                    let gold = lerp(ORANGE, GOLD, w);
                    let brightness = (0.3 + 0.7 * l.min(1.0)).max(core);
                    lerp(gold, GLOW_WHITE, core).map(|channel| (channel * brightness).min(255.0))
                }
            };
            px[i] = Some(colour);
        }
        px
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_galaxy_is_dark_until_it_grows_and_fades_away() {
        let mut galaxy = Galaxy::new(false);
        assert!(galaxy.draw().iter().all(Option::is_none));
        galaxy.grow();
        for _ in 0..80 {
            galaxy.tick(0.05);
        }
        let lit = galaxy.draw().iter().filter(|p| p.is_some()).count();
        assert!(lit > 100, "lit {lit}");
        galaxy.fade();
        for _ in 0..40 {
            galaxy.tick(0.05);
        }
        assert!(!galaxy.visible());
    }

    #[test]
    fn the_galaxy_is_gold() {
        let mut galaxy = Galaxy::new(true);
        galaxy.grow();
        let px = galaxy.draw();
        let centre = px[(H / 2) * W + W / 2].expect("the bulge is lit");
        assert!(centre[0] >= centre[1] && centre[1] >= centre[2]);
    }
}
