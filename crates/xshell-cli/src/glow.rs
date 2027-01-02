//! The glow on the chat's `›`: at the prompt it wanders through xshell's
//! red, orange and pink, with now and then a touch of gold, hurrying and
//! dawdling, without repeating itself. While xshell waits on the person (a list to choose from, a
//! question) it fades to gold, and at the next prompt back to red. Typing
//! `//` strikes it: it flares almost white and settles to gold. See
//! docs/design-guidelines.md.
//!
//! The line editor blocks while it waits for a key, so a thread recolours
//! the one cell. It finds the `›` from the cursor, which is where the
//! editor (or the picker) left it. During a turn the input rows have
//! places of their own, and chat.rs knows them.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::chat;

type Colour = [f32; 3];

/// The prompt's red, as the design has it.
const RED: Colour = [236.0, 42.0, 30.0];
const ORANGE: Colour = [255.0, 118.0, 14.0];
const PINK: Colour = [250.0, 70.0, 130.0];
/// The galaxy's gold, and a yellower one beside it.
const GOLD: Colour = [255.0, 175.0, 0.0];
const YELLOW: Colour = [255.0, 200.0, 48.0];

/// How long the change between red and gold takes.
const FADE_SECONDS: f32 = 0.9;

/// The flare as `//` is typed: nearly white, and the change to gold under it
/// is quicker. It peaks late enough to be seen: the `›` is left alone for
/// `SETTLE` after a key.
const FLARE: Colour = [255.0, 244.0, 205.0];
const STRIKE_SECONDS: f32 = 0.4;
const FLARE_PEAK: f32 = 0.18;
const FLARE_SECONDS: f32 = 0.85;

/// How long the line must have been left alone before the `›` is
/// recoloured: the editor says where the cursor goes just before it moves
/// it there. A key press draws the prompt in the current colour anyway.
const SETTLE: Duration = Duration::from_millis(80);

/// Whose turn it is, which is what the colour says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tone {
    /// The model's side: red.
    Model,
    /// xshell waits on the person: gold.
    Person,
    /// The person types a `//` command, which is for xshell: gold, after a
    /// flare.
    Command,
}

struct State {
    began: Instant,
    tone: Tone,
    /// When the tone last changed, and the colour it changed from.
    turned: Option<(Instant, Colour)>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

/// Where the `›` is, from the cursor.
struct Mark {
    rows_up: usize,
    column: usize,
    /// The window it was placed in; after a resize it may be elsewhere.
    size: (usize, usize),
    placed: Instant,
    /// The colour last sent, so that only changes are.
    shown: String,
}

static MARK: Mutex<Option<Mark>> = Mutex::new(None);

/// Whether animations are held still.
fn still() -> bool {
    std::env::var_os("XSHELL_REDUCED_MOTION").is_some_and(|value| !value.is_empty() && value != "0")
}

/// Between -1 and 1 and back, `rate` radians a second.
fn wave(at: f64, rate: f64, phase: f64) -> f64 {
    (at * rate + phase).sin()
}

/// How much faster than the clock the red glow runs, on average.
const PACE: f64 = 2.6;

/// The red glow's own time: it runs from almost still to twice its pace.
/// (In f64, so a chat left open for days still moves smoothly.)
fn uneven(seconds: f64) -> f64 {
    let at = seconds * PACE;
    at + 1.05 * wave(at, 0.47, 0.0) + 0.42 * wave(at, 1.13, 1.0)
}

/// The model's side `seconds` in: red to orange, and into pink more when it
/// is not orange. Gold comes up slowly over those, every thirteen seconds or
/// so, and not all the way: full gold is for waiting on the person. The
/// waves' rates share no beat, so it does not repeat.
fn red_glow(seconds: f64) -> Colour {
    let at = uneven(seconds);
    let warm = 0.5 + 0.5 * (at * 0.83 + 1.7 * wave(at, 0.31, 0.0)).sin();
    let pink = 0.5 + 0.5 * (at * 0.57 + 2.1 + 1.3 * wave(at, 0.23, 0.0)).sin();
    let gold = chat::ease(((wave(at, 0.19, 4.0) - 0.3) / 0.7) as f32);
    let colour = chat::super_lerp(
        chat::super_lerp(RED, ORANGE, warm as f32),
        PINK,
        (pink * (1.0 - warm * 0.6)) as f32,
    );
    chat::super_lerp(colour, YELLOW, gold * 0.75)
}

/// Waiting on the person: gold to yellow and back, every three seconds.
fn gold_glow(seconds: f64) -> Colour {
    let along = 0.5 - 0.5 * (seconds * std::f64::consts::PI / 1.5).cos();
    chat::super_lerp(GOLD, YELLOW, along as f32)
}

/// How strongly the flare shows, `seconds` after `//` was typed.
fn flare(seconds: f32) -> f32 {
    let up = chat::ease(seconds / FLARE_PEAK);
    let down = chat::ease((seconds - FLARE_PEAK) / (FLARE_SECONDS - FLARE_PEAK));
    0.9 * up * (1.0 - down)
}

impl State {
    fn new() -> Self {
        Self {
            began: Instant::now(),
            tone: Tone::Model,
            turned: None,
        }
    }

    fn colour(&self, now: Instant, still: bool) -> Colour {
        if still {
            return match self.tone {
                Tone::Model => RED,
                Tone::Person | Tone::Command => GOLD,
            };
        }
        let since = |then: Instant| now.saturating_duration_since(then);
        let seconds = since(self.began).as_secs_f64();
        let target = match self.tone {
            Tone::Model => red_glow(seconds),
            Tone::Person | Tone::Command => gold_glow(seconds),
        };
        let Some((at, from)) = self.turned else {
            return target;
        };
        let turning = since(at).as_secs_f32();
        if self.tone == Tone::Command {
            let colour = chat::super_lerp(from, target, chat::ease(turning / STRIKE_SECONDS));
            chat::super_lerp(colour, FLARE, flare(turning))
        } else {
            chat::super_lerp(from, target, chat::ease(turning / FADE_SECONDS))
        }
    }

    fn turn(&mut self, tone: Tone, now: Instant) {
        if self.tone != tone {
            self.turned = Some((now, self.colour(now, false)));
            self.tone = tone;
        }
    }

    /// Typing a command only takes the place of the model's red: a question
    /// stays gold until it is answered.
    fn command(&mut self, typing: bool, now: Instant) {
        match (self.tone, typing) {
            (Tone::Model, true) => self.turn(Tone::Command, now),
            (Tone::Command, false) => self.turn(Tone::Model, now),
            _ => {}
        }
    }
}

/// Fade to `tone`'s colours, from whatever shows now.
pub(crate) fn turn(tone: Tone) {
    if let Ok(mut state) = STATE.lock() {
        state
            .get_or_insert_with(State::new)
            .turn(tone, Instant::now());
    }
}

/// The line being typed is now `line`: gold while it is a `//` command.
pub(crate) fn typing(line: &str) {
    if let Ok(mut state) = STATE.lock() {
        state
            .get_or_insert_with(State::new)
            .command(line.trim_start().starts_with("//"), Instant::now());
    }
}

/// A prompt is about to be drawn: nothing is asked of the person any more.
/// A command typed during the turn may be carried over to it, so that is
/// left for the line to say.
pub(crate) fn prompting() {
    if let Ok(mut state) = STATE.lock() {
        let state = state.get_or_insert_with(State::new);
        if state.tone == Tone::Person {
            state.turn(Tone::Model, Instant::now());
        }
    }
}

/// The `›`'s colour now, as an escape sequence.
pub(crate) fn colour() -> String {
    let colour = STATE.lock().map_or(RED, |mut state| {
        state
            .get_or_insert_with(State::new)
            .colour(Instant::now(), still())
    });
    chat::rgb_fg(chat::to_rgb(colour))
}

/// The `›` is `rows_up` above the cursor, in `column` (from 0).
pub(crate) fn mark(rows_up: usize, column: usize) {
    if let Ok(mut mark) = MARK.lock() {
        *mark = Some(Mark {
            rows_up,
            column,
            size: chat::size(),
            placed: Instant::now(),
            shown: String::new(),
        });
    }
}

/// The `›` no longer waits for anything: leave it as it is. Returns once a
/// recolouring under way is done.
pub(crate) fn unmark() {
    if let Ok(mut mark) = MARK.lock() {
        *mark = None;
    }
}

/// The editor is about to draw `line`, with the cursor at `pos`, after a
/// prompt `prompt` columns wide whose `›` is in `column`.
pub(crate) fn mark_line(prompt: usize, column: usize, line: &str, pos: usize) {
    let (columns, rows) = chat::size();
    match rows_above(
        prompt,
        line,
        pos,
        columns,
        rows.saturating_sub(chat::bar_rows()),
    ) {
        Some(rows_up) => mark(rows_up, column),
        None => unmark(),
    }
}

/// How many rows the cursor is under the line's first one. None when that
/// row has scrolled away, or when the text's width is not certain (wide
/// characters or line breaks in a line that wraps).
fn rows_above(prompt: usize, line: &str, pos: usize, columns: usize, rows: usize) -> Option<usize> {
    let columns = columns.max(1);
    if line.chars().any(char::is_control) {
        return None;
    }
    if !line.is_ascii() {
        return (prompt + line.chars().count() * 2 < columns).then_some(0);
    }
    if (prompt + line.len()) / columns + 1 > rows {
        return None;
    }
    Some((prompt + pos.min(line.len())) / columns)
}

/// Recolour the marked `›` while the chat screen is up. Held still, it still
/// has to change between red and gold.
pub(crate) fn start() {
    // One cell, some forty bytes: over SSH it goes as often.
    let every = Duration::from_millis(crate::util::frame_ms(66, 66));
    std::thread::spawn(move || {
        while chat::active() {
            std::thread::sleep(every);
            recolour();
        }
    });
}

fn recolour() {
    // Not while the screen is being moved, by who may be about to `unmark`.
    let Ok(drawing) = chat::drawing().try_lock() else {
        return;
    };
    // Held until the write is done, so `unmark` waits for it.
    let Ok(mut held) = MARK.lock() else {
        return;
    };
    let Some(mark) = held.as_mut() else {
        drop((held, drawing));
        chat::recolour_live();
        return;
    };
    if mark.placed.elapsed() < SETTLE || mark.size != chat::size() || !crate::resize::fits() {
        return;
    }
    let colour = colour();
    if mark.shown == colour {
        return;
    }
    // The cursor is not hidden for this: hiding it would make it flash.
    chat::write_now(&recolour_text(mark.rows_up, mark.column, &colour));
    mark.shown = colour;
}

fn recolour_text(rows_up: usize, column: usize, colour: &str) -> String {
    let up = if rows_up > 0 {
        format!("\x1b[{rows_up}A")
    } else {
        String::new()
    };
    format!("\x1b7{up}\x1b[{}G\x1b[1m{colour}›\x1b[0m\x1b8", column + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn largest_change(a: Colour, b: Colour) -> f32 {
        (0..3).map(|i| (a[i] - b[i]).abs()).fold(0.0, f32::max)
    }

    #[test]
    fn the_glow_hurries_and_dawdles_but_never_jumps() {
        const FRAME: f64 = 0.066;
        for glow in [red_glow, gold_glow] {
            // The first ten minutes, and as many after a week.
            for start in [0.0, 604_800.0] {
                for frame in 0..9000 {
                    let at = start + f64::from(frame) * FRAME;
                    let change = largest_change(glow(at), glow(at + FRAME));
                    assert!(change < 20.0, "{change} at {at}");
                }
            }
        }
        // Its pace over a second varies widely, and never runs backwards far.
        let paces: Vec<f64> = (0..600)
            .map(|second| uneven(f64::from(second) + 1.0) - uneven(f64::from(second)))
            .collect();
        assert!(paces.iter().any(|pace| *pace < PACE * 0.4));
        assert!(paces.iter().any(|pace| *pace > PACE * 1.6));
        assert!(paces.iter().all(|pace| *pace > -0.2));
    }

    #[test]
    fn red_only_touches_gold_and_gold_stays_gold() {
        let mut reached = [false; 3];
        let mut touches = 0;
        for step in 0..6000 {
            let at = f64::from(step) * 0.1;
            // Gold's green is over 170; the model's side seldom gets there.
            let red = red_glow(at);
            touches += usize::from(red[1] > 170.0);
            assert!(gold_glow(at)[1] > 170.0);
            for (reached, colour) in reached.iter_mut().zip([RED, ORANGE, PINK]) {
                *reached |= largest_change(red, colour) < 15.0;
            }
        }
        // It does get to all three, and to gold for a small part of the time.
        assert_eq!(reached, [true; 3]);
        assert!((60..600).contains(&touches), "{touches}");
    }

    #[test]
    fn red_fades_to_gold_and_back() {
        let mut state = State::new();
        let start = state.began;
        let at = |seconds: f32| start + Duration::from_secs_f32(seconds);
        let before = state.colour(at(2.0), false);
        state.turn(Tone::Person, at(2.0));
        assert_eq!(state.colour(at(2.0), false), before);
        let half = state.colour(at(2.45), false)[1];
        assert!(half > before[1] && half < 175.0, "{half}");
        assert!(state.colour(at(3.0), false)[1] > 170.0);
        // Asking for the tone it has changes nothing.
        state.turn(Tone::Person, at(3.0));
        assert!(state.colour(at(3.0), false)[1] > 170.0);
        state.turn(Tone::Model, at(4.0));
        assert!(state.colour(at(4.0), false)[1] > 170.0);
        assert!(state.colour(at(5.0), false)[1] < 125.0);
    }

    #[test]
    fn typing_a_command_flares_and_settles_to_gold() {
        let mut state = State::new();
        let start = state.began;
        let at = |seconds: f32| start + Duration::from_secs_f32(seconds);
        let before = state.colour(at(2.0), false);
        state.command(true, at(2.0));
        // It starts from the colour that shows, and peaks nearly white.
        assert_eq!(state.colour(at(2.0), false), before);
        let peak = state.colour(at(2.0 + FLARE_PEAK), false);
        assert!(peak[1] > 200.0 && peak[2] > 150.0, "{peak:?}");
        // Typing on does not strike it again; it is gold like a question.
        state.command(true, at(2.5));
        assert_eq!(state.colour(at(3.0), false), gold_glow(3.0));
        // The slashes deleted, it fades back to red from there.
        state.command(false, at(3.0));
        assert_eq!(state.colour(at(3.0), false), gold_glow(3.0));
        assert_eq!(state.colour(at(4.0), false), red_glow(4.0));
    }

    #[test]
    fn typing_leaves_a_question_gold() {
        let mut state = State::new();
        let now = state.began;
        state.turn(Tone::Person, now);
        for typing in [true, false] {
            state.command(typing, now);
            assert_eq!(state.tone, Tone::Person);
        }
    }

    #[test]
    fn held_still_it_is_plain_red_or_gold() {
        let mut state = State::new();
        let later = state.began + Duration::from_secs(3);
        assert_eq!(state.colour(later, true), RED);
        state.command(true, later);
        assert_eq!(state.colour(later, true), GOLD);
        state.turn(Tone::Person, later);
        assert_eq!(state.colour(later, true), GOLD);
    }

    #[test]
    fn the_marker_is_found_from_the_cursor() {
        assert_eq!(rows_above(4, "", 0, 20, 10), Some(0));
        assert_eq!(rows_above(4, &"x".repeat(15), 15, 20, 10), Some(0));
        // A full row puts the cursor at the start of the next.
        assert_eq!(rows_above(4, &"x".repeat(16), 16, 20, 10), Some(1));
        assert_eq!(rows_above(4, &"x".repeat(40), 40, 20, 10), Some(2));
        // Moved back to the start of a wrapped line.
        assert_eq!(rows_above(4, &"x".repeat(40), 0, 20, 10), Some(0));
        // Its row scrolled away.
        assert_eq!(rows_above(4, &"x".repeat(200), 0, 20, 10), None);
        // Wide text is only certain on one row.
        assert_eq!(rows_above(4, "héllo", 6, 20, 10), Some(0));
        assert_eq!(rows_above(4, &"é".repeat(12), 24, 20, 10), None);
        assert_eq!(rows_above(4, "a\nb", 3, 20, 10), None);
    }

    #[test]
    fn recolouring_leaves_the_cursor_where_it_was() {
        let text = recolour_text(0, 2, "C");
        assert_eq!(text, "\x1b7\x1b[3G\x1b[1mC›\x1b[0m\x1b8");
        assert!(recolour_text(2, 2, "C").starts_with("\x1b7\x1b[2A\x1b[3G"));
        // It is never hidden or shown: that would make it flash.
        assert!(!text.contains("?25"));
    }
}
