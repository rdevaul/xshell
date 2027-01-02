//! A list to choose from in the chat: ↑ ↓ (or k j) move, ⏎ chooses, esc
//! (or q) closes. Drawn under the prompt inside the margin, in gold like
//! every question xshell asks, with the waiting scanner on the bottom row;
//! cleared again once answered.

use std::io::{IsTerminal, Read, Write};
use std::os::fd::AsRawFd;
use std::sync::Mutex;

/// One row: what it is, a short state, and a grey note after it whose
/// first part (`bold`) stands out.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Item {
    pub label: String,
    pub state: String,
    pub tone: Tone,
    pub bold: String,
    pub detail: String,
}

/// The state's colour: grey, red for the current one, gold for one that
/// waits on a person.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Tone {
    #[default]
    Grey,
    Red,
    Gold,
}

/// How many rows show at once; the chosen one stays in view.
const WINDOW: usize = 8;

/// What a key does to the choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Key {
    Up,
    Down,
    Choose,
    Close,
    Other,
}

/// The keys in `bytes`, one read's worth. A lone esc closes; esc followed by
/// a sequence is an arrow (or something to ignore).
fn keys(bytes: &[u8]) -> Vec<Key> {
    let mut out = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let rest = &bytes[index..];
        let (key, used) = match rest {
            [0x1b, b'[' | b'O', b'A', ..] => (Key::Up, 3),
            [0x1b, b'[' | b'O', b'B', ..] => (Key::Down, 3),
            [0x1b, b'[' | b'O', _, ..] => (Key::Other, 3),
            [0x1b] => (Key::Close, 1),
            [0x1b, ..] => (Key::Close, 1),
            [b'k', ..] => (Key::Up, 1),
            [b'j', ..] | [b'\t', ..] => (Key::Down, 1),
            [b'\r' | b'\n', ..] => (Key::Choose, 1),
            [b'q' | 0x03 | 0x04, ..] => (Key::Close, 1),
            _ => (Key::Other, 1),
        };
        out.push(key);
        index += used;
    }
    out
}

/// What the chosen row starts with, after the margin: the `›` is bold.
const MARKER: &str = "\x1b[1m";

/// Whether `line` is the chosen row, with the `›`.
fn is_chosen(line: &str) -> bool {
    line.strip_prefix(crate::chat::MARGIN)
        .is_some_and(|line| line.starts_with(MARKER) || line.starts_with('›'))
}

/// The list in at most `room` rows, a row to an item, for the box a turn
/// shows it in (chat.rs), and which of them is the chosen one. With no
/// room for more, the chosen one alone.
pub(crate) fn boxed(
    title: &str,
    hint: &str,
    items: &[Item],
    chosen: usize,
    columns: usize,
    room: usize,
) -> (Vec<String>, usize) {
    // The title and the keys, and the count when some are out of view.
    let window = if items.len().min(WINDOW) + 2 + usize::from(items.len() > WINDOW) <= room {
        WINDOW
    } else {
        room.saturating_sub(3)
    };
    let mut lines = lay_out(title, hint, items, chosen, columns, window.max(1), false);
    let at = lines.iter().position(|line| is_chosen(line)).unwrap_or(0);
    if window == 0 {
        return (vec![lines.swap_remove(at)], 0);
    }
    (lines, at)
}

/// `text` in rows of at most `room` characters, broken at spaces (a word
/// longer than a row is cut into pieces).
fn wrap(text: &str, room: usize) -> Vec<String> {
    let mut rows = Vec::new();
    let mut row = String::new();
    for word in text.split_whitespace() {
        let mut word = word.to_owned();
        while word.chars().count() > room {
            if !row.is_empty() {
                rows.push(std::mem::take(&mut row));
            }
            let head: String = word.chars().take(room).collect();
            word = word.chars().skip(room).collect();
            rows.push(head);
        }
        if !row.is_empty() && row.chars().count() + 1 + word.chars().count() > room {
            rows.push(std::mem::take(&mut row));
        }
        if !row.is_empty() {
            row.push(' ');
        }
        row.push_str(&word);
    }
    if !row.is_empty() || rows.is_empty() {
        rows.push(row);
    }
    rows
}

/// `text` in one row of at most `room` characters.
fn cut(text: &str, room: usize) -> String {
    if text.chars().count() <= room {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(room.saturating_sub(1)).collect();
    cut.truncate(cut.trim_end().len());
    cut.push('…');
    cut
}

/// The rows to draw for `items` with `chosen` picked.
fn rows_in(title: &str, hint: &str, items: &[Item], chosen: usize, columns: usize) -> Vec<String> {
    lay_out(title, hint, items, chosen, columns, WINDOW, true)
}

/// `window` items at once; a note longer than its row goes on under itself
/// (`wrapped`) or is cut with `…`.
fn lay_out(
    title: &str,
    hint: &str,
    items: &[Item],
    chosen: usize,
    columns: usize,
    window: usize,
    wrapped: bool,
) -> Vec<String> {
    let styled = crate::chat::styled();
    let paint = |code: &str, text: &str| {
        if styled {
            format!("{code}{text}\x1b[0m")
        } else {
            text.to_owned()
        }
    };
    const GOLD: &str = "\x1b[38;5;214m";
    const GREY: &str = "\x1b[38;5;245m";
    const RED: &str = "\x1b[38;5;160m";
    let state_width = items
        .iter()
        .map(|item| item.state.chars().count())
        .max()
        .unwrap_or(0);
    let margin = crate::chat::MARGIN;
    let width = items
        .iter()
        .map(|item| item.label.chars().count())
        .max()
        .unwrap_or(0)
        .min(28);
    let mut out = vec![format!(
        "{margin}{}  {}",
        paint(GOLD, title),
        paint(GREY, hint)
    )];
    let first = chosen.saturating_sub(window - 1);
    for (index, item) in items.iter().enumerate().skip(first).take(window) {
        let label: String = item.label.chars().take(28).collect();
        let pad = " ".repeat(width.saturating_sub(label.chars().count()));
        let marker = if index == chosen {
            paint(&format!("{MARKER}{}", crate::glow::colour()), "›")
        } else {
            " ".into()
        };
        let mut line = format!("{margin}{marker} {label}{pad}  ");
        let mut used = margin.len() + 2 + width + 2;
        if state_width > 0 {
            let tone = match item.tone {
                Tone::Grey => GREY,
                Tone::Red => RED,
                Tone::Gold => GOLD,
            };
            line.push_str(&paint(tone, &format!("{:<state_width$}", item.state)));
            line.push_str("  ");
            used += state_width + 2;
        }
        // The note in full, between the margins: it wraps at spaces onto
        // rows that start under it. Its first part is bold.
        let room = columns
            .saturating_sub(used + crate::chat::RIGHT_PAD)
            .max(12);
        let bold_words = item.bold.split_whitespace().count();
        let text = format!("{}{}", item.bold, item.detail);
        let mut word_index = 0;
        let rows = if wrapped {
            wrap(&text, room)
        } else {
            vec![cut(&text, room)]
        };
        for (row_index, row) in rows.into_iter().enumerate() {
            if row_index > 0 {
                out.push(line);
                line = " ".repeat(used);
            }
            let mut first = true;
            for word in row.split(' ') {
                if !first {
                    line.push(' ');
                }
                first = false;
                let tone = if word_index < bold_words {
                    format!("\x1b[1m{GREY}")
                } else {
                    GREY.to_owned()
                };
                line.push_str(&paint(&tone, word));
                word_index += 1;
            }
        }
        out.push(line);
    }
    if items.len() > window {
        out.push(format!(
            "{margin}{}",
            paint(GREY, &format!("  {} of {}", chosen + 1, items.len()))
        ));
    }
    out.push(format!(
        "{margin}{}",
        paint(GREY, "↑↓ choose   ⏎ select   esc close")
    ));
    out
}

/// The list on the screen, to draw it again when the window changes size.
struct Open {
    title: String,
    hint: String,
    items: Vec<Item>,
    chosen: usize,
    /// How wide each of its rows was drawn.
    widths: Vec<usize>,
}

static OPEN: Mutex<Option<Open>> = Mutex::new(None);

fn open() -> std::sync::MutexGuard<'static, Option<Open>> {
    OPEN.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// How many rows lines of these widths take in a window `columns` wide.
fn height(widths: &[usize], columns: usize) -> usize {
    let columns = columns.max(1);
    widths
        .iter()
        .map(|width| width.div_ceil(columns).max(1))
        .sum()
}

impl Open {
    /// The list for a window `columns` wide, in at most `room` rows, and
    /// how many rows its end is under the row with the `›`.
    fn laid_out(&mut self, columns: usize, room: usize) -> (Vec<String>, usize) {
        let mut lines = rows_in(&self.title, &self.hint, &self.items, self.chosen, columns);
        if lines.len() > room {
            (lines, _) = boxed(
                &self.title,
                &self.hint,
                &self.items,
                self.chosen,
                columns,
                room,
            );
        }
        self.widths = lines
            .iter()
            .map(|line| crate::chat::visible_width(line))
            .collect();
        let at = lines.iter().position(|line| is_chosen(line)).unwrap_or(0);
        (lines, height(&self.widths[at..], columns) - 1)
    }
}

/// The open list for a new window size, for resize.rs to put in its place.
pub(crate) fn redrawn(columns: usize, room: usize) -> Option<crate::resize::Block> {
    let mut open = open();
    let open = open.as_mut()?;
    // The cursor is at the end of its last row.
    let up = height(&open.widths, columns) - 1;
    let (lines, under) = open.laid_out(columns, room);
    let rows = height(&open.widths, columns);
    crate::glow::unmark();
    crate::glow::mark(under, crate::chat::MARGIN.len());
    let last = open.widths.last().copied().unwrap_or(0);
    Some(crate::resize::Block {
        up,
        rows,
        text: lines.join("\r\n"),
        cursor: (rows - 1, last.min(columns - 1)),
    })
}

/// Let the person choose one of `items`, starting on `start`. None when
/// they close it, or when there is no terminal to ask on.
pub(crate) fn pick(title: &str, hint: &str, items: &[Item], start: usize) -> Option<usize> {
    // The last row closes the list, as esc does.
    let mut rows = items.to_vec();
    rows.push(Item {
        label: "close".into(),
        detail: "esc".into(),
        ..Item::default()
    });
    pick_rows(title, hint, &rows, start).filter(|chosen| *chosen < items.len())
}

fn pick_rows(title: &str, hint: &str, items: &[Item], start: usize) -> Option<usize> {
    let stdin = std::io::stdin();
    if items.is_empty() || !stdin.is_terminal() || !std::io::stdout().is_terminal() {
        return None;
    }
    let fd = stdin.as_raw_fd();
    // SAFETY: `saved` is a live termios for tcgetattr to fill.
    let mut saved: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    if unsafe { libc::tcgetattr(fd, &mut saved) } != 0 {
        return None;
    }
    let mut raw = saved;
    raw.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG);
    raw.c_cc[libc::VMIN] = 1;
    raw.c_cc[libc::VTIME] = 0;
    // SAFETY: `raw` is a valid termios copied from the terminal's own.
    unsafe {
        libc::tcsetattr(fd, libc::TCSAFLUSH, &raw);
    }
    crate::chat::hide_cursor(true);
    crate::chat::waiting(true);
    let mut out = std::io::stdout();
    let mut chosen = start.min(items.len() - 1);
    let draw = |out: &mut std::io::Stdout, chosen: usize| {
        crate::resize::refit();
        let _drawing = crate::chat::drawing().lock();
        let columns = crate::chat::columns();
        let mut open = open();
        let first = open.is_none();
        let open = open.get_or_insert_with(|| Open {
            title: title.to_owned(),
            hint: hint.to_owned(),
            items: items.to_vec(),
            chosen,
            widths: Vec::new(),
        });
        open.chosen = chosen;
        let drawn = height(&open.widths, columns);
        let (lines, under) = open.laid_out(columns, crate::chat::transcript_rows());
        let mut text = String::from("\x1b[?25l");
        if first {
            text.push_str("\r\n");
        } else if drawn > 1 {
            text.push_str(&format!("\r\x1b[{}A", drawn - 1));
        } else {
            text.push('\r');
        }
        text.push_str(&lines.join("\x1b[K\r\n"));
        text.push_str("\x1b[K");
        // Rows a longer list had. The chat's own rows under it stay.
        let left = drawn.saturating_sub(height(&open.widths, columns));
        if left > 0 {
            text.push_str(&"\r\n\x1b[K".repeat(left));
            text.push_str(&format!("\x1b[{left}A"));
        }
        crate::glow::unmark();
        let _ = out.write_all(text.as_bytes());
        let _ = out.flush();
        // The `›` fades from the prompt's red to gold while the list waits.
        crate::glow::mark(under, crate::chat::MARGIN.len());
    };
    draw(&mut out, chosen);
    let mut buffer = [0u8; 64];
    let answer = loop {
        let Ok(count) = stdin.lock().read(&mut buffer) else {
            break None;
        };
        if count == 0 {
            break None;
        }
        let mut done = None;
        for key in keys(&buffer[..count]) {
            match key {
                Key::Up => chosen = chosen.saturating_sub(1),
                Key::Down => chosen = (chosen + 1).min(items.len() - 1),
                Key::Choose => done = Some(Some(chosen)),
                Key::Close => done = Some(None),
                Key::Other => {}
            }
            if done.is_some() {
                break;
            }
        }
        if let Some(answer) = done {
            break answer;
        }
        draw(&mut out, chosen);
    };
    // Take the list away again, and the terminal back as it was. In the
    // chat the transcript comes down over the rows it had.
    crate::resize::refit();
    crate::glow::unmark();
    let drawing = crate::chat::drawing().lock();
    let drawn = open()
        .take()
        .map_or(0, |open| height(&open.widths, crate::chat::columns()));
    let _ = out.write_all(format!("\r{}\x1b[?25h", "\x1b[2K\x1b[A".repeat(drawn)).as_bytes());
    let _ = out.flush();
    drop(drawing);
    crate::chat::close_gap(drawn);
    crate::chat::waiting(false);
    crate::chat::hide_cursor(false);
    // SAFETY: `saved` is the termios tcgetattr filled above.
    unsafe {
        libc::tcsetattr(fd, libc::TCSAFLUSH, &saved);
    }
    answer
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arrows_letters_and_esc_are_read() {
        assert_eq!(
            keys(b"\x1b[A\x1b[Bkj\r"),
            [Key::Up, Key::Down, Key::Up, Key::Down, Key::Choose]
        );
        assert_eq!(keys(b"\x1b"), [Key::Close]);
        assert_eq!(keys(b"q"), [Key::Close]);
        assert_eq!(keys(b"\x1bOA"), [Key::Up]);
        assert_eq!(keys(b"\x1b[C"), [Key::Other]);
    }

    #[test]
    fn the_chosen_row_stays_in_view() {
        let items: Vec<Item> = (0..20)
            .map(|n| Item {
                label: format!("chat-{n}"),
                ..Item::default()
            })
            .collect();
        let shown = rows_in("sessions", "", &items, 15, 80).join("\n");
        assert!(shown.contains("chat-15"), "{shown}");
        assert!(!shown.contains("chat-3 "), "{shown}");
        assert!(shown.contains("16 of 20"), "{shown}");
    }

    #[test]
    fn rows_are_counted_as_the_terminal_wraps_them() {
        assert_eq!(height(&[0, 40, 41, 100], 100), 4);
        assert_eq!(height(&[0, 40, 41, 100], 40), 1 + 1 + 2 + 3);
    }

    #[test]
    fn an_open_list_is_laid_out_for_the_window() {
        let mut open = Open {
            title: "models".into(),
            hint: String::new(),
            items: (0..12)
                .map(|n| Item {
                    label: format!("model-{n}"),
                    ..Item::default()
                })
                .collect(),
            chosen: 5,
            widths: Vec::new(),
        };
        for (columns, room) in [(100, 40), (60, 12), (30, 6), (14, 4)] {
            let (lines, under) = open.laid_out(columns, room);
            assert!(lines.len() <= room, "{} of {room}", lines.len());
            assert_eq!(open.widths.len(), lines.len());
            let at = lines.iter().position(|line| is_chosen(line)).unwrap();
            assert!(lines[at].contains("model-5"), "{}", lines[at]);
            assert_eq!(under, height(&open.widths[at..], columns) - 1);
        }
    }

    #[test]
    fn the_box_takes_the_rows_it_is_given() {
        let items: Vec<Item> = (0..12)
            .map(|n| Item {
                label: format!("model-{n}"),
                detail: "a long note about it ".repeat(9),
                ..Item::default()
            })
            .collect();
        for room in 4..20 {
            for chosen in [0, 5, 11] {
                let (lines, at) = boxed("models", "", &items, chosen, 60, room);
                assert!(lines.len() <= room, "{} of {room}", lines.len());
                assert!(lines[at].contains(&format!("model-{chosen} ")));
                assert!(!lines.last().unwrap().contains("model-"));
            }
        }
        // A short list shows whole when it just fits.
        let (lines, _) = boxed("models", "", &items[..5], 0, 60, 7);
        assert_eq!(lines.len(), 7);
        // Hardly any room: the chosen one alone.
        for room in 0..4 {
            let (lines, at) = boxed("models", "", &items, 7, 60, room);
            assert_eq!((lines.len(), at), (1, 0));
            assert!(lines[0].contains("model-7"));
        }
    }

    #[test]
    fn a_recap_wraps_under_its_column() {
        let items = vec![Item {
            label: "bees".into(),
            state: "current".into(),
            tone: Tone::Red,
            bold: "Fixing hive drift.".into(),
            detail: " Recalibrated the humidity probes and logged the offsets.".into(),
        }];
        let strip = |text: &str| {
            let mut out = String::new();
            let mut escape = false;
            for ch in text.chars() {
                match (escape, ch) {
                    (false, '\x1b') => escape = true,
                    (true, 'm') => escape = false,
                    (true, _) => {}
                    (false, ch) => out.push(ch),
                }
            }
            out
        };
        let rows = rows_in("sessions", "", &items, 0, 60);
        let first = strip(&rows[1]);
        let second = strip(&rows[2]);
        assert!(first.contains("current  Fixing hive drift."), "{first}");
        assert!(first.chars().count() <= 58 && second.chars().count() <= 58);
        // The rest goes on, under the recap's column, nothing cut.
        let column = first[..first.find("Fixing").unwrap()].chars().count();
        assert_eq!(second.len() - second.trim_start().len(), column, "{second}");
        assert!(!first.contains('…') && !second.contains('…'));
        assert!(format!("{first} {}", second.trim()).ends_with("logged the offsets."));
    }
}
