//! A cell buffer for the welcome screen and the escape sequences that draw
//! it. Only cells that changed since the last frame are written.
//!
//! Colours are written as 24-bit SGR or as entries 16–255 of the 256-colour
//! table, never as the 16 colours a terminal theme may remap: the welcome
//! screen has to look the same in every theme.

use std::fmt::Write as _;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Rgb(pub u8, pub u8, pub u8);

impl Rgb {
    pub fn from_f32(rgb: [f32; 3]) -> Self {
        let channel = |value: f32| value.round().clamp(0.0, 255.0) as u8;
        Self(channel(rgb[0]), channel(rgb[1]), channel(rgb[2]))
    }
}

/// How many colours the terminal shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Depth {
    Truecolor,
    Ansi256,
    /// No colour at all: text attributes only.
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Style {
    pub fg: Option<Rgb>,
    pub bg: Option<Rgb>,
    pub bold: bool,
    pub italic: bool,
}

impl Style {
    pub fn fg(rgb: Rgb) -> Self {
        Self {
            fg: Some(rgb),
            ..Self::default()
        }
    }

    pub fn bold(mut self) -> Self {
        self.bold = true;
        self
    }

    pub fn italic(mut self) -> Self {
        self.italic = true;
        self
    }

    pub fn on(mut self, bg: Option<Rgb>) -> Self {
        if self.bg.is_none() {
            self.bg = bg;
        }
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    pub ch: char,
    pub style: Style,
}

impl Cell {
    pub fn blank(bg: Option<Rgb>) -> Self {
        Self {
            ch: ' ',
            style: Style {
                bg,
                ..Style::default()
            },
        }
    }
}

/// One frame: `width` × `height` cells, all of them single-width.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub width: usize,
    pub height: usize,
    cells: Vec<Cell>,
    background: Option<Rgb>,
}

impl Frame {
    pub fn new(width: usize, height: usize, background: Option<Rgb>) -> Self {
        Self {
            width,
            height,
            cells: vec![Cell::blank(background); width * height],
            background,
        }
    }

    pub fn background(&self) -> Option<Rgb> {
        self.background
    }

    #[cfg(test)]
    pub fn get(&self, x: usize, y: usize) -> Option<&Cell> {
        (x < self.width && y < self.height).then(|| &self.cells[y * self.width + x])
    }

    /// Set one cell; anything outside the frame is dropped.
    pub fn set(&mut self, x: isize, y: isize, ch: char, style: Style) {
        if x < 0 || y < 0 {
            return;
        }
        let (x, y) = (x as usize, y as usize);
        if x >= self.width || y >= self.height {
            return;
        }
        self.cells[y * self.width + x] = Cell {
            ch,
            style: style.on(self.background),
        };
    }

    /// Write `text` from column `x`, clipped to the frame.
    pub fn text(&mut self, x: isize, y: isize, text: &str, style: Style) -> isize {
        let mut column = x;
        for ch in text.chars() {
            self.set(column, y, ch, style);
            column += 1;
        }
        column
    }

    /// Write spans centred on row `y`.
    pub fn centred(&mut self, y: isize, spans: &[(String, Style)]) {
        let width: usize = spans.iter().map(|(text, _)| text.chars().count()).sum();
        let mut x = (self.width as isize - width as isize) / 2;
        for (text, style) in spans {
            x = self.text(x, y, text, *style);
        }
    }
}

/// Writes frames to the terminal, keeping the last one to diff against.
pub struct Screen {
    depth: Depth,
    previous: Option<Frame>,
}

impl Screen {
    pub fn new(depth: Depth) -> Self {
        Self {
            depth,
            previous: None,
        }
    }

    /// Forget the last frame, so the next one is drawn whole.
    pub fn invalidate(&mut self) {
        self.previous = None;
    }

    /// The bytes that turn the last frame into `frame`.
    pub fn render(&mut self, frame: &Frame) -> String {
        let mut out = String::new();
        let previous = self
            .previous
            .take()
            .filter(|previous| previous.width == frame.width && previous.height == frame.height);
        if previous.is_none() {
            out.push_str("\x1b[0m");
            if let Some(bg) = frame.background() {
                out.push_str(&sgr(&Style::default().on(Some(bg)), self.depth));
            }
            out.push_str("\x1b[2J");
        }
        let mut style: Option<Style> = None;
        for y in 0..frame.height {
            let mut cursor_at: Option<usize> = None;
            for x in 0..frame.width {
                let cell = frame.cells[y * frame.width + x];
                if let Some(previous) = &previous
                    && previous.cells[y * frame.width + x] == cell
                {
                    continue;
                }
                // Writing the bottom-right cell scrolls some terminals.
                if y + 1 == frame.height && x + 1 == frame.width && frame.height > 1 {
                    continue;
                }
                if cursor_at != Some(x) {
                    let _ = write!(out, "\x1b[{};{}H", y + 1, x + 1);
                }
                if style != Some(cell.style) {
                    out.push_str(&sgr(&cell.style, self.depth));
                    style = Some(cell.style);
                }
                out.push(cell.ch);
                cursor_at = Some(x + 1);
            }
        }
        out.push_str("\x1b[0m");
        self.previous = Some(frame.clone());
        out
    }
}

/// The SGR sequence for `style`, starting from a reset.
pub fn sgr(style: &Style, depth: Depth) -> String {
    let mut out = String::from("\x1b[0");
    if style.bold {
        out.push_str(";1");
    }
    if style.italic {
        out.push_str(";3");
    }
    match depth {
        Depth::None => {}
        Depth::Truecolor => {
            if let Some(Rgb(r, g, b)) = style.fg {
                let _ = write!(out, ";38;2;{r};{g};{b}");
            }
            if let Some(Rgb(r, g, b)) = style.bg {
                let _ = write!(out, ";48;2;{r};{g};{b}");
            }
        }
        Depth::Ansi256 => {
            if let Some(fg) = style.fg {
                let _ = write!(out, ";38;5;{}", to_256(fg));
            }
            if let Some(bg) = style.bg {
                let _ = write!(out, ";48;5;{}", to_256(bg));
            }
        }
    }
    out.push('m');
    out
}

/// Brand colours with hand-picked 256-colour entries, closer to the eye
/// than the nearest cube colour.
const BRAND_256: &[(Rgb, u8)] = &[
    (Rgb(255, 30, 55), 197), // red
    (Rgb(255, 59, 78), 197),
    (Rgb(255, 40, 84), 197), // gradient
    (Rgb(255, 20, 90), 197), // gradient
    (Rgb(255, 0, 95), 197),  // hot red
    (Rgb(255, 0, 60), 197),  // red
    (Rgb(210, 18, 46), 197), // deep red
    (Rgb(225, 15, 50), 197), // xshell red
    (Rgb(235, 30, 55), 197), // prompt red
    (Rgb(235, 0, 95), 161),  // gradient
    (Rgb(215, 0, 95), 197),  // crimson
    (Rgb(255, 135, 0), 208), // orange
    (Rgb(255, 175, 0), 214), // gold
    (Rgb(80, 220, 140), 78), // online green
];

/// The nearest entry 16–255 of the 256-colour table. Entries 0–15 are the
/// theme's and are never chosen.
pub fn to_256(rgb: Rgb) -> u8 {
    if let Some((_, index)) = BRAND_256.iter().find(|(brand, _)| *brand == rgb) {
        return *index;
    }
    // xshell's reds (the text, its gradient, the prompt, the mark) all fall
    // back to one deep pink, xterm 197.
    if rgb.0 >= 190 && rgb.1 <= 70 && rgb.2 <= 100 && rgb.0 > rgb.2 + 100 {
        return 197;
    }
    // A coloured source keeps its hue: the grey ramp is not a candidate, and
    // a difference in hue counts for more than one in brightness. Plain
    // nearest-colour turns dim golds and reds grey.
    thread_local! {
        static CACHE: std::cell::RefCell<std::collections::HashMap<Rgb, u8>> =
            std::cell::RefCell::default();
    }
    if let Some(index) = CACHE.with(|cache| cache.borrow().get(&rgb).copied()) {
        return index;
    }
    let chroma = rgb.0.max(rgb.1).max(rgb.2) - rgb.0.min(rgb.1).min(rgb.2);
    let coloured = chroma >= 16;
    let index = (16..=255u8)
        // A coloured source never lands on a grey, in the ramp or the cube.
        .filter(|index| {
            let Rgb(r, g, b) = table_256(*index);
            !coloured || !(r == g && g == b)
        })
        .min_by_key(|index| perceived_distance(rgb, table_256(*index)))
        .unwrap_or(16);
    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.len() > 8192 {
            cache.clear();
        }
        cache.insert(rgb, index);
    });
    index
}

/// The colour of entry 16–255 of the 256-colour table.
pub fn table_256(index: u8) -> Rgb {
    const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    if index >= 232 {
        let grey = 8 + 10 * (index - 232);
        return Rgb(grey, grey, grey);
    }
    let cube = index.saturating_sub(16);
    Rgb(
        LEVELS[usize::from(cube / 36)],
        LEVELS[usize::from(cube / 6 % 6)],
        LEVELS[usize::from(cube % 6)],
    )
}

/// Brightness difference plus three times the difference in colour (luma
/// and two colour-difference axes), plus a weight on the difference in hue
/// angle for coloured sources: the cube cannot be both dim and saturated, so
/// a dim gold should land on a dark gold, not a dull rose or a grey of
/// similar brightness.
fn perceived_distance(a: Rgb, b: Rgb) -> i64 {
    let split = |c: Rgb| {
        let (r, g, b) = (i64::from(c.0), i64::from(c.1), i64::from(c.2));
        let y = (299 * r + 587 * g + 114 * b) / 1000;
        (y, r - y, b - y)
    };
    let (ya, ra, ba) = split(a);
    let (yb, rb, bb) = split(b);
    let mut distance = (ya - yb).pow(2) + 3 * ((ra - rb).pow(2) + (ba - bb).pow(2));
    if ra.abs() + ba.abs() >= 16 && rb.abs() + bb.abs() > 0 {
        let angle = |r: i64, b: i64| (b as f64).atan2(r as f64);
        let mut turn = (angle(ra, ba) - angle(rb, bb)).abs();
        if turn > std::f64::consts::PI {
            turn = std::f64::consts::TAU - turn;
        }
        distance += (20_000.0 * turn * turn) as i64;
    }
    distance
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_colour_ever_uses_the_theme_entries() {
        for r in (0..=255).step_by(5) {
            for g in (0..=255).step_by(15) {
                for b in (0..=255).step_by(15) {
                    let index = to_256(Rgb(r as u8, g as u8, b as u8));
                    assert!(index >= 16, "{r},{g},{b} -> {index}");
                }
            }
        }
        let style = Style {
            fg: Some(Rgb(0, 0, 0)),
            bg: Some(Rgb(255, 255, 255)),
            bold: true,
            italic: false,
        };
        for depth in [Depth::Truecolor, Depth::Ansi256, Depth::None] {
            let sequence = sgr(&style, depth);
            for theme in 30..=37 {
                assert!(!sequence.contains(&format!(";{theme}m")));
                assert!(!sequence.contains(&format!(";{theme};")));
            }
            assert!(!sequence.contains(";9"), "{sequence}");
        }
    }

    #[test]
    fn dim_golds_stay_gold_in_256_colours() {
        for level in [0.3f32, 0.5, 0.8, 1.0] {
            let gold = Rgb::from_f32([255.0 * level, 214.0 * level, 143.0 * level]);
            let mapped = table_256(to_256(gold));
            assert!(mapped.0 > mapped.2, "{gold:?} -> {mapped:?}");
            assert!(to_256(gold) < 232, "{gold:?} went grey");
        }
    }

    #[test]
    fn brand_and_grey_colours_map_to_their_chosen_entries() {
        assert_eq!(to_256(Rgb(255, 30, 55)), 197);
        assert_eq!(to_256(Rgb(255, 0, 95)), 197);
        assert_eq!(to_256(Rgb(215, 0, 95)), 197);
        assert_eq!(to_256(Rgb(210, 18, 46)), 197);
        assert_eq!(to_256(Rgb(238, 52, 30)), 197, "the gradient's orange end");
        assert_eq!(to_256(Rgb(255, 175, 0)), 214);
        assert_eq!(to_256(Rgb(255, 135, 0)), 208);
        assert_eq!(to_256(Rgb(128, 128, 128)), 244);
        assert!((232..=255).contains(&to_256(Rgb(11, 11, 14))));
    }

    #[test]
    fn only_changed_cells_are_written() {
        let mut screen = Screen::new(Depth::Truecolor);
        let mut frame = Frame::new(10, 3, None);
        frame.text(0, 0, "hello", Style::default());
        let first = screen.render(&frame);
        assert!(first.contains("\x1b[2J") && first.contains("hello"));
        let unchanged = screen.render(&frame);
        assert_eq!(unchanged, "\x1b[0m");
        frame.set(1, 0, 'a', Style::default());
        let changed = screen.render(&frame);
        assert!(changed.contains("\x1b[1;2H") && changed.ends_with("a\x1b[0m"));
        assert!(!changed.contains("hello"));
    }

    #[test]
    fn text_is_clipped_to_the_frame() {
        let mut frame = Frame::new(1, 1, None);
        frame.text(-3, 0, "abcdef", Style::default());
        frame.centred(5, &[("ignored".into(), Style::default())]);
        assert_eq!(frame.get(0, 0).unwrap().ch, 'd');
        let mut screen = Screen::new(Depth::Ansi256);
        screen.render(&frame);
    }
}
