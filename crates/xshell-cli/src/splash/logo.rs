//! The xshell mark: a chancery-italic lowercase x in half-block pixels,
//! turning slowly, 4×4 dithered into seven bands, with faint scanlines,
//! static and glitch bursts. Colour takes over behind a ragged edge when a
//! model answers, and pans back out when it stops answering.

use super::screen::Rgb;

/// Pixels across and down; two pixel rows make one terminal row.
pub const W: usize = 28;
pub const H: usize = 24;
pub const ROWS: usize = H / 2;

const TS: f32 = 0.58;
const TH: f32 = 0.25;
const TAPER: f32 = 0.45;
const NS: f32 = 0.50;
const NH: f32 = 0.10;
const END: f32 = 0.92;
const HOOK: f32 = 0.32;
const DROP: f32 = 0.30;
const BALL: f32 = 0.17;
const LEAN: f32 = 0.30;
const DEPTH: f32 = 0.30;
/// Extra thickness when edge-on.
const EDGE_THICKNESS: f32 = 0.42;
const MARGIN: f32 = 1.34;
/// Seconds for colour to sweep across.
const PAN: f32 = 1.6;
/// Seconds for one turn.
const TURN: f32 = 14.0;

/// Single-width glyphs only, so a glitch never shifts the row.
const GLYPHS: &[char] = &[
    'ｦ', 'ｱ', 'ｲ', 'ｳ', 'ｴ', 'ｵ', 'ｶ', 'ｷ', 'ｸ', 'ｹ', 'ｺ', 'ｻ', 'ｼ', 'ｽ', 'ｾ', 'ｿ', 'ﾀ', 'ﾁ', 'ﾂ',
    'ﾃ', 'ﾄ', 'ﾅ', 'ﾆ', 'ﾇ', 'ﾈ', 'ﾉ', 'ﾊ', 'ﾋ', 'ﾌ', 'ﾍ', 'ﾎ', 'ﾏ', 'ﾐ', 'ﾑ', 'ﾒ', 'ﾓ', 'ﾔ', 'ﾕ',
    'ﾖ', 'ﾗ', 'ﾘ', 'ﾙ', 'ﾚ', 'ﾛ', 'ﾜ', 'ﾝ', '0', '1', '2', '3', '4', '5', '7', '8', '9', 'I', 'V',
    'X', 'L', 'C', 'D', 'M', ':', '=', '+', '*', '<', '>', '|',
];

/// Red (true red in 256 colours, xterm 196) → hot red (xterm 197) → crimson (161) → orange (208) → red.
/// In 24-bit colour the reds lean warm, toward fire; in 256 colours they
/// map to the same xterm reds as before.
const PALETTE: [(f32, [f32; 3]); 5] = [
    (0.0, [255.0, 48.0, 30.0]),
    (0.25, [255.0, 22.0, 42.0]),
    (0.5, [232.0, 30.0, 36.0]),
    (0.75, [255.0, 135.0, 0.0]),
    (1.0, [255.0, 48.0, 30.0]),
];

/// The orange the mark takes first, before the wave turns it red.
const FIRE: [f32; 3] = [255.0, 122.0, 12.0];
/// After the colour arrives, how long the mark stays orange, then how long
/// the red wave takes to cross it.
const FIRE_HOLD: f32 = 0.7;
const FIRE_WAVE: f32 = 1.3;

const BAYER: [[f32; 4]; 4] = [
    [0.0, 8.0, 2.0, 10.0],
    [12.0, 4.0, 14.0, 6.0],
    [3.0, 11.0, 1.0, 9.0],
    [15.0, 7.0, 13.0, 5.0],
];

pub type Px = Option<[f32; 3]>;

pub fn lerp(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    let t = t.clamp(0.0, 1.0);
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

/// The brand palette, looping red → hot red → crimson → orange.
pub fn palette(t: f32) -> [f32; 3] {
    let t = t.rem_euclid(1.0);
    for pair in PALETTE.windows(2) {
        let ((t0, c0), (t1, c1)) = (pair[0], pair[1]);
        if t <= t1 {
            return lerp(c0, c1, (t - t0) / (t1 - t0));
        }
    }
    PALETTE[0].1
}

pub fn hash(a: i32, b: i32, c: i32) -> u32 {
    let mut h = a.wrapping_mul(73856093) ^ b.wrapping_mul(19349663) ^ c.wrapping_mul(83492791);
    h = (h ^ ((h as u32) >> 16) as i32).wrapping_mul(0x45d9f3b);
    h = (h ^ ((h as u32) >> 16) as i32).wrapping_mul(0x45d9f3b);
    (h ^ ((h as u32) >> 16) as i32) as u32
}

fn mix(a: i32, b: i32, c: i32) -> u32 {
    hash(a.wrapping_mul(7) + 1, b.wrapping_mul(13) + 3, c)
}

/// A small deterministic generator (mulberry32).
#[derive(Debug, Clone)]
pub struct Rng(u32);

impl Rng {
    pub fn new(seed: u32) -> Self {
        Self(seed)
    }

    pub fn next(&mut self) -> f32 {
        self.0 = self.0.wrapping_add(0x6D2B79F5);
        let mut t = self.0;
        t = (t ^ (t >> 15)).wrapping_mul(1 | t);
        t = (t.wrapping_add((t ^ (t >> 7)).wrapping_mul(61 | t))) ^ t;
        ((t ^ (t >> 14)) as f64 / 4294967296.0) as f32
    }
}

/// Whether the letter covers (u, v) in its own plane.
fn covers(u: f32, v: f32) -> bool {
    if v.abs() > 1.0 {
        return false;
    }
    let g = u + LEAN * v;
    if v.abs() <= END && (g - TS * v).abs() <= TH * (1.0 - TAPER * v * v) {
        return true;
    }
    let top = -TS * END;
    let foot = TS * END;
    for (along, cv, sign) in [(top - g, -END + 0.04, 1.0), (g - foot, END - 0.04, -1.0)] {
        if (0.0..=HOOK).contains(&along) {
            let s = along / HOOK;
            if (v - (cv + sign * DROP * s * s)).abs() <= 0.085 * (1.0 - s) + 0.035 {
                return true;
            }
        }
    }
    if v.abs() <= END && (g + NS * v).abs() <= NH {
        return true;
    }
    let eg = NS * END + 0.06;
    for (bg, bv) in [(eg, -END + 0.02), (-eg, END - 0.02)] {
        let (dg, dv) = (g - bg, v - bv);
        if dg * dg + dv * dv <= BALL * BALL {
            return true;
        }
    }
    false
}

const UNIT: f32 = 2.0 * MARGIN / H as f32;

/// Cast a ray through the turning slab; returns the plane coordinate hit and
/// whether it was the letter's face (rather than its side).
fn cast(x: f32, v: f32, s: f32, c: f32) -> Option<(f32, bool)> {
    // Faked thickness: the slab grows as the letter turns edge-on, so its
    // side reads as a solid edge rather than a hairline.
    let half = (DEPTH + EDGE_THICKNESS * (1.0 - c.abs()).powi(4)) / 2.0;
    if c.abs() < 1e-3 {
        if (x * s).abs() > half {
            return None;
        }
        for i in 0..=48 {
            let u = -1.2 + 2.4 * i as f32 / 48.0;
            if covers(u, v) {
                return Some((u, false));
            }
        }
        return None;
    }
    let near = if c > 0.0 { half } else { -half };
    let wi = (near - x * s) / c;
    let wo = (-near - x * s) / c;
    let ui = x * c - wi * s;
    let uo = x * c - wo * s;
    if covers(ui, v) {
        return Some((ui, true));
    }
    let n = ((uo - ui).abs() / (UNIT * 0.5)).ceil().clamp(1.0, 24.0) as usize;
    for i in 1..=n {
        let u = ui + (uo - ui) * i as f32 / n as f32;
        if covers(u, v) {
            return Some((u, false));
        }
    }
    None
}

#[derive(Debug, Clone, Copy)]
struct Pan {
    start: f32,
    arriving: bool,
}

#[derive(Debug, Clone)]
struct Glitch {
    next: f32,
    end: f32,
    density: u32,
    shift_row: Option<usize>,
    shift: isize,
    frame: i32,
}

/// One drawn frame of the mark.
pub struct MarkFrame {
    /// `W` × `H` pixels.
    pub px: Vec<Px>,
    /// `W` × `ROWS` glitch glyphs over the pixels.
    pub glyphs: Vec<Option<(char, [f32; 3])>>,
    /// A row shifted sideways by a glitch, and by how many columns.
    pub shift: Option<(usize, isize)>,
}

pub struct Mark {
    angle: f32,
    spin: f32,
    now: f32,
    colour: f32,
    target: f32,
    pan: Option<Pan>,
    /// When the colour finished arriving: the mark is orange, then a wave
    /// turns it red.
    fired_at: Option<f32>,
    glitch: Glitch,
    rng: Rng,
    still: bool,
}

impl Mark {
    pub fn new(still: bool) -> Self {
        let mut rng = Rng::new(0x5eedc0de);
        let next = 1.6 + rng.next() * 2.0;
        Self {
            angle: 0.0,
            spin: 1.0,
            now: 0.0,
            colour: 0.0,
            fired_at: None,
            target: 0.0,
            pan: None,
            glitch: Glitch {
                next,
                end: 0.0,
                density: 0,
                shift_row: None,
                shift: 0,
                frame: 0,
            },
            rng,
            still,
        }
    }

    /// Seconds the mark has been animating.
    pub fn now(&self) -> f32 {
        self.now
    }

    /// How coloured the mark is now, 0–1.
    pub fn colour(&self) -> f32 {
        self.colour
    }

    /// Whether the mark has its colour and the red wave has crossed it:
    /// what the galaxy waits for.
    pub fn fired(&self) -> bool {
        self.still
            || self
                .fired_at
                .is_some_and(|at| self.now - at >= FIRE_HOLD + FIRE_WAVE)
    }

    /// How far the red wave has gone, 0 (all orange) to 1 (all red).
    fn wave(&self) -> f32 {
        if self.still {
            return 1.0;
        }
        self.fired_at.map_or(0.0, |at| {
            ((self.now - at - FIRE_HOLD) / FIRE_WAVE).clamp(0.0, 1.0)
        })
    }

    /// Colour in (1) or out (0); the change pans across.
    pub fn set_colour(&mut self, target: f32) {
        if (target - self.target).abs() < f32::EPSILON {
            return;
        }
        self.target = target;
        if self.still {
            self.colour = target;
            self.pan = None;
        } else if target > 0.0 {
            self.pan = Some(Pan {
                start: self.now,
                arriving: true,
            });
        } else if self.colour > 0.0 {
            self.pan = Some(Pan {
                start: self.now,
                arriving: false,
            });
        }
    }

    /// Advance by `dt` seconds.
    pub fn tick(&mut self, dt: f32) {
        if self.still {
            self.angle = 0.0;
            return;
        }
        self.now += dt;
        self.spin += (1.0 - self.spin) * (dt * 2.5).min(1.0);
        // Turns the same way as the galaxy.
        self.angle = (self.angle - dt * std::f32::consts::TAU / TURN * self.spin)
            .rem_euclid(std::f32::consts::TAU);
        self.tick_glitch();
    }

    fn tick_glitch(&mut self) {
        let g = &mut self.glitch;
        g.frame = g.frame.wrapping_add(1);
        g.shift_row = None;
        if self.now >= g.next {
            g.end = self.now + 0.12 + self.rng.next() * 0.16;
            g.next = self.now + 2.2 + self.rng.next() * 2.8;
        }
        if self.now < g.end {
            g.density = 60 + (self.rng.next() * 80.0) as u32;
            if self.rng.next() < 0.5 {
                g.shift_row = Some((self.rng.next() * ROWS as f32) as usize % ROWS);
                let sign = if self.rng.next() < 0.5 { -1 } else { 1 };
                g.shift = sign * (1 + (self.rng.next() * 2.0) as isize);
            }
        } else {
            g.density = if self.rng.next() < 0.04 { 4 } else { 0 };
        }
    }

    fn edge_at(&self, p: f32, py: usize) -> f32 {
        let e = p * p * (3.0 - 2.0 * p);
        e * (W as f32 + 10.0) - 5.0 + (mix((py / 3) as i32, (self.now * 16.0) as i32, 5) % 7) as f32
            - 3.0
    }

    pub fn draw(&mut self) -> MarkFrame {
        let still = self.still;
        let now = self.now;
        let mut pan_p = None;
        let mut pan_arriving = true;
        if still {
            self.colour = self.target;
        } else if let Some(pan) = self.pan {
            let p = (now - pan.start) / PAN;
            if p >= 1.0 {
                self.colour = if pan.arriving { 1.0 } else { 0.0 };
                self.fired_at = pan.arriving.then_some(now);
                self.pan = None;
            } else if p >= 0.0 {
                pan_p = Some(p);
                pan_arriving = pan.arriving;
                self.colour = if pan.arriving { p } else { 1.0 - p };
            }
        } else {
            self.colour = self.target;
        }
        if self.colour < 1.0 && self.pan.is_some() {
            self.fired_at = None;
        }
        let colour = self.colour;
        // The red wave: a ragged diagonal front from the top left, a few
        // pixels soft. Behind it the mark is red, ahead of it orange.
        let wave = self.wave();
        let red_at = |x: usize, py: usize| -> f32 {
            if wave >= 1.0 {
                return 1.0;
            }
            let reach = wave * (W + H) as f32 * 1.15 - 4.0;
            let ragged = (mix(py as i32, (now * 12.0) as i32, 13) % 5) as f32 - 2.0;
            ((reach - (x + py) as f32 + ragged) / 4.0).clamp(0.0, 1.0)
        };
        let fire = |hue: [f32; 3]| -> [f32; 3] {
            let level = hue.iter().copied().fold(0.0, f32::max) / 255.0;
            lerp(hue, FIRE.map(|q| q * level), 0.8)
        };
        let bursting = !still && self.glitch.density >= 40;
        let progress = |p: f32| if pan_arriving { p } else { 1.0 - p };
        let colour_at = |x: usize, py: usize| -> f32 {
            let Some(p) = pan_p else { return colour };
            let edge = self.edge_at(progress(p), py);
            let xf = x as f32;
            let mut on = xf < edge;
            if xf >= edge
                && xf < edge + 6.0
                && mix((py / 2) as i32, (now * 16.0) as i32, 9) % 100 < 18
            {
                on = !on;
            }
            if on { 1.0 } else { 0.0 }
        };
        let split_at = |x: usize, py: usize| -> usize {
            if let Some(p) = pan_p
                && (x as f32 - self.edge_at(progress(p), py)).abs() < 3.0
            {
                return 2;
            }
            usize::from(bursting)
        };
        let phase = if still { 0.0 } else { now / 24.0 };
        let (s, c) = self.angle.sin_cos();
        let mut px: Vec<Px> = vec![None; W * H];
        for py in 0..H {
            // A quarter shorter than its natural height.
            let v = (py as f32 + 0.5 - H as f32 / 2.0) * UNIT / 0.75;
            if v.abs() > 1.0 {
                continue;
            }
            for x in 0..W {
                let Some((u, face)) = cast((x as f32 + 0.5 - W as f32 / 2.0) * UNIT, v, s, c)
                else {
                    continue;
                };
                let gg = u + LEAN * v;
                let t = ((gg + 1.0) / 2.0 * 0.55 + (v + 1.0) / 2.0 * 0.45).clamp(0.0, 1.0);
                let (mono, hue) = if face {
                    let light = 0.55 + 0.45 * c.abs();
                    let band = (s * 1.3 - gg) / 0.16;
                    let sheen = 0.22 * (-band * band).exp() * c.abs();
                    let l = ((1.0 - 0.42 * t) * light + sheen).min(1.0) * 255.0;
                    let base = palette(t * 0.6 + phase).map(|q| q * light);
                    ([l, l, l], lerp(base, [255.0; 3], sheen))
                } else {
                    // The side, lit nearly as well as the face when it turns
                    // toward the viewer, so an edge-on letter stays visible.
                    let light = 0.45 + 0.4 * s.abs();
                    let l = light * (1.0 - 0.3 * t) * 255.0;
                    let hue = palette(t * 0.6 + phase).map(|q| (q * light * 1.25).min(255.0));
                    ([l, l, l], hue)
                };
                let hue = lerp(fire(hue), hue, red_at(x, py));
                px[py * W + x] = Some(lerp(mono, hue, colour_at(x, py)));
            }
        }
        if !still {
            // Static: denser while the mark is still black and white.
            // Static changes four times a second: easy on the eyes.
            let frame = (now * 4.0) as i32;
            let lit: Vec<bool> = px.iter().map(Option::is_some).collect();
            for y in 0..H {
                for x in 0..W {
                    if lit[y * W + x] {
                        continue;
                    }
                    // Even over the whole mark, not denser near the letter:
                    // static that follows the turning letter reads as trails.
                    let n = hash(x as i32, y as i32, frame);
                    let threshold = if colour < 0.5 { 40 } else { 20 };
                    if n % 1000 >= threshold {
                        continue;
                    }
                    let level = 0.16 + ((n >> 20) & 255) as f32 / 255.0 * 0.18;
                    let grey = [level * 255.0; 3];
                    let tinted =
                        palette(x as f32 / W as f32 * 0.6 + phase).map(|q| q * level * 1.6);
                    px[y * W + x] = Some(lerp(grey, tinted, colour));
                }
            }
            // Red/blue split at the colour edge and during bursts.
            let source = px.clone();
            for y in 0..H {
                for x in 0..W {
                    let k = split_at(x, y);
                    if k == 0 {
                        continue;
                    }
                    let left = if x >= k { source[y * W + x - k] } else { None };
                    let middle = source[y * W + x];
                    let right = if x + k < W {
                        source[y * W + x + k]
                    } else {
                        None
                    };
                    if left.is_none() && middle.is_none() && right.is_none() {
                        continue;
                    }
                    px[y * W + x] = Some([
                        left.map_or(0.0, |p| p[0]),
                        middle.map_or(0.0, |p| p[1]),
                        right.map_or(0.0, |p| p[2]),
                    ]);
                }
            }
        }
        dither(&mut px, W);
        let mut glyphs = vec![None; W * ROWS];
        if !still && self.glitch.density > 0 {
            let g = &self.glitch;
            for row in 0..ROWS {
                for col in 0..W {
                    let p = px[row * 2 * W + col].or(px[(row * 2 + 1) * W + col]);
                    // Glitch glyphs hold for two frames.
                    let h1 = hash(col as i32, row as i32, g.frame / 2);
                    if let Some(p) = p
                        && h1 % 1000 < g.density
                    {
                        glyphs[row * W + col] = Some((
                            GLYPHS[(h1 >> 12) as usize % GLYPHS.len()],
                            lerp(p, [255.0; 3], 0.35),
                        ));
                        continue;
                    }
                    let h2 = hash(col as i32 + 997, row as i32, g.frame / 2);
                    if p.is_none() && bursting && h2 % 1000 < g.density {
                        let tint =
                            lerp(palette(col as f32 / W as f32 * 0.6 + phase), [0.0; 3], 0.45);
                        glyphs[row * W + col] = Some((
                            GLYPHS[(h2 >> 12) as usize % GLYPHS.len()],
                            lerp([90.0; 3], tint, colour),
                        ));
                    }
                }
            }
        }
        MarkFrame {
            px,
            glyphs,
            shift: if still {
                None
            } else {
                self.glitch.shift_row.map(|row| (row, self.glitch.shift))
            },
        }
    }
}

/// 4×4 ordered dither into seven levels per channel, with faint scanlines.
pub fn dither(px: &mut [Px], width: usize) {
    let step = 255.0 / 6.0;
    for (i, pixel) in px.iter_mut().enumerate() {
        let Some(p) = pixel else { continue };
        let (x, y) = (i % width, i / width);
        let threshold = (BAYER[y % 4][x % 4] + 0.5) / 16.0 - 0.5;
        let scan = if y % 2 == 1 { 0.88 } else { 1.0 };
        let q =
            p.map(|channel| ((channel * scan / step + threshold).round().clamp(0.0, 6.0)) * step);
        *pixel = Some(if q.iter().sum::<f32>() == 0.0 {
            [21.0; 3]
        } else {
            q
        });
    }
}

pub fn rgb(p: [f32; 3]) -> Rgb {
    // Faded into the terminal's own background, when it is known.
    Rgb::from_f32(crate::chat::over_background(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pixels the letter covers when turned to `angle`.
    fn coverage(angle: f32) -> usize {
        let (s, c) = angle.sin_cos();
        let mut lit = 0;
        for py in 0..H {
            let v = (py as f32 + 0.5 - H as f32 / 2.0) * UNIT / 0.75;
            if v.abs() > 1.0 {
                continue;
            }
            for x in 0..W {
                if cast((x as f32 + 0.5 - W as f32 / 2.0) * UNIT, v, s, c).is_some() {
                    lit += 1;
                }
            }
        }
        lit
    }

    #[test]
    fn the_mark_stays_visible_edge_on() {
        let facing = coverage(0.0);
        for step in 0..=36 {
            let angle = step as f32 * 5.0_f32.to_radians();
            let seen = coverage(angle);
            assert!(seen * 10 >= facing * 7, "{}°: {seen} of {facing}", step * 5);
        }
    }

    #[test]
    fn the_still_mark_draws_an_x_in_grey() {
        let mut mark = Mark::new(true);
        let frame = mark.draw();
        let lit = frame.px.iter().filter(|p| p.is_some()).count();
        assert!(lit > 60 && lit < W * H / 2, "lit {lit}");
        assert!(frame.glyphs.iter().all(Option::is_none));
        for p in frame.px.iter().flatten() {
            assert!((p[0] - p[1]).abs() < 1.0 && (p[1] - p[2]).abs() < 1.0);
        }
    }

    #[test]
    fn colour_pans_in_and_settles() {
        let mut mark = Mark::new(false);
        mark.set_colour(1.0);
        for _ in 0..10 {
            mark.tick(0.05);
            mark.draw();
        }
        assert!(mark.colour() > 0.0 && mark.colour() < 1.0);
        for _ in 0..40 {
            mark.tick(0.05);
            mark.draw();
        }
        assert_eq!(mark.colour(), 1.0);
        mark.set_colour(0.0);
        for _ in 0..60 {
            mark.tick(0.05);
            mark.draw();
        }
        assert_eq!(mark.colour(), 0.0);
    }

    #[test]
    fn a_long_run_stays_in_bounds() {
        let mut mark = Mark::new(false);
        mark.set_colour(1.0);
        for _ in 0..2000 {
            mark.tick(0.05);
            let frame = mark.draw();
            assert_eq!(frame.px.len(), W * H);
            if let Some((row, shift)) = frame.shift {
                assert!(row < ROWS && shift.abs() <= 2);
            }
        }
    }
}
