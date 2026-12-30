//! A cell buffer for the welcome screen and the escape sequences that draw
//! it. Only cells that changed since the last frame are written.
//!
//! Colours are written as 24-bit SGR or as entries 16–255 of the 256-colour
//! table, never as the 16 colours a terminal theme may remap: the welcome
//! screen has to look the same in every theme.

use std::fmt::Write as _;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
    (Rgb(255, 59, 78), 203),   // red
    (Rgb(255, 79, 176), 205),  // pink
    (Rgb(224, 112, 200), 205), // model-name pink
    (Rgb(255, 107, 138), 204), // focus pink
    (Rgb(168, 85, 247), 135),  // purple
    (Rgb(255, 138, 61), 209),  // orange
    (Rgb(80, 220, 140), 78),   // online green
];

/// The nearest entry 16–255 of the 256-colour table. Entries 0–15 are the
/// theme's and are never chosen.
pub fn to_256(rgb: Rgb) -> u8 {
    if let Some((_, index)) = BRAND_256.iter().find(|(brand, _)| *brand == rgb) {
        return *index;
    }
    const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    let level = |value: u8| -> usize {
        LEVELS
            .iter()
            .enumerate()
            .min_by_key(|(_, level)| (i32::from(**level) - i32::from(value)).abs())
            .map_or(0, |(index, _)| index)
    };
    let distance = |a: Rgb, b: Rgb| -> i32 {
        let d = |x: u8, y: u8| (i32::from(x) - i32::from(y)).pow(2);
        d(a.0, b.0) + d(a.1, b.1) + d(a.2, b.2)
    };
    let (r, g, b) = (level(rgb.0), level(rgb.1), level(rgb.2));
    let cube = Rgb(LEVELS[r], LEVELS[g], LEVELS[b]);
    let cube_index = 16 + 36 * r + 6 * g + b;
    let mean = (u32::from(rgb.0) + u32::from(rgb.1) + u32::from(rgb.2)) / 3;
    let grey_step = ((mean.saturating_sub(3)) / 10).min(23) as u8;
    let grey_value = 8 + 10 * grey_step;
    let grey = Rgb(grey_value, grey_value, grey_value);
    if distance(rgb, grey) < distance(rgb, cube) {
        232 + grey_step
    } else {
        cube_index as u8
    }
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
    fn brand_and_grey_colours_map_to_their_chosen_entries() {
        assert_eq!(to_256(Rgb(255, 59, 78)), 203);
        assert_eq!(to_256(Rgb(168, 85, 247)), 135);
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
