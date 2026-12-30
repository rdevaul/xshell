use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use serde::Deserialize;
use std::env;
use std::io::{self, IsTerminal, Write};
use std::mem;
use std::path::Path;
use terminal_size::{Width, terminal_size};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
use xshell_core::text::{is_display_hazard, is_terminal_hazard};

const DEFAULT_WIDTH: usize = 80;
const MIN_WIDTH: usize = 20;
const MAX_WIDTH: usize = 512;
const MAX_PENDING_BYTES: usize = 64 * 1024;
const MAX_BLOCK_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum OutputMode {
    #[default]
    Auto,
    Always,
    Never,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct RenderingConfig {
    pub markdown: OutputMode,
    pub color: OutputMode,
    pub width: Option<usize>,
}

impl Default for RenderingConfig {
    fn default() -> Self {
        Self {
            markdown: OutputMode::Auto,
            color: OutputMode::Auto,
            width: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderOptions {
    markdown: bool,
    ansi: bool,
    width: usize,
}

impl RenderOptions {
    pub fn resolve(
        config: &RenderingConfig,
        markdown_override: Option<OutputMode>,
        color_override: Option<OutputMode>,
    ) -> Result<Self> {
        let stdout_is_terminal = io::stdout().is_terminal();
        Self::resolve_for(
            config,
            markdown_override,
            color_override,
            stdout_is_terminal,
            env::var_os("NO_COLOR").is_some(),
            detected_width(),
        )
    }

    fn resolve_for(
        config: &RenderingConfig,
        markdown_override: Option<OutputMode>,
        color_override: Option<OutputMode>,
        stdout_is_terminal: bool,
        no_color: bool,
        detected_width: usize,
    ) -> Result<Self> {
        let width = config.width.unwrap_or(detected_width);
        if !(MIN_WIDTH..=MAX_WIDTH).contains(&width) {
            bail!("rendering width must be between {MIN_WIDTH} and {MAX_WIDTH} columns");
        }
        let markdown = enabled(
            markdown_override.unwrap_or(config.markdown),
            stdout_is_terminal,
        );
        let ansi = markdown
            && !no_color
            && enabled(color_override.unwrap_or(config.color), stdout_is_terminal);
        Ok(Self {
            markdown,
            ansi,
            width,
        })
    }

    /// The same options, wrapping `columns` narrower (at least the
    /// minimum width), for output set in from the left edge.
    pub fn narrower(self, columns: usize) -> Self {
        Self {
            width: self.width.saturating_sub(columns).max(MIN_WIDTH),
            ..self
        }
    }
}

fn enabled(mode: OutputMode, is_terminal: bool) -> bool {
    match mode {
        OutputMode::Auto => is_terminal,
        OutputMode::Always => true,
        OutputMode::Never => false,
    }
}

fn detected_width() -> usize {
    env::var("COLUMNS")
        .ok()
        .and_then(|value| value.parse().ok())
        .or_else(|| terminal_size().map(|(Width(width), _)| usize::from(width)))
        .unwrap_or(DEFAULT_WIDTH)
        .clamp(MIN_WIDTH, MAX_WIDTH)
}

/// A presentation-only renderer for one agent response. Input is sanitized
/// before either Markdown parsing or plain streaming, and the caller retains
/// the original response for history and auditing.
pub struct AgentRenderer {
    options: RenderOptions,
    sanitizer: TerminalSanitizer,
    pending: String,
    block: Vec<String>,
    block_bytes: usize,
    fence: Option<Fence>,
    received_delta: bool,
    wrote_any: bool,
    ends_with_newline: bool,
}

impl AgentRenderer {
    pub fn new(options: RenderOptions) -> Self {
        Self {
            options,
            sanitizer: TerminalSanitizer::default(),
            pending: String::new(),
            block: Vec::new(),
            block_bytes: 0,
            fence: None,
            received_delta: false,
            wrote_any: false,
            ends_with_newline: true,
        }
    }

    pub fn received_delta(&self) -> bool {
        self.received_delta
    }

    pub fn push<W: Write>(&mut self, input: &str, output: &mut W) -> io::Result<()> {
        self.received_delta = true;
        let sanitized = self.sanitizer.push(input);
        if sanitized.is_empty() {
            return Ok(());
        }
        if !self.options.markdown {
            output.write_all(sanitized.as_bytes())?;
            self.note_output(&sanitized);
            output.flush()?;
            return Ok(());
        }

        self.pending.push_str(&sanitized);
        // Walk the complete lines and remove them in one step afterwards:
        // removing each from the front would copy the rest every time, which
        // is quadratic in a large document of short lines (M-13).
        let pending = mem::take(&mut self.pending);
        let mut consumed = 0;
        let mut result = Ok(());
        while let Some(length) = pending[consumed..].find('\n') {
            let line = pending[consumed..consumed + length].to_owned();
            consumed += length + 1;
            result = self.process_line(line, output);
            if result.is_err() {
                break;
            }
        }
        self.pending = pending;
        self.pending.drain(..consumed);
        result?;
        let streaming_threshold = self.options.width.saturating_mul(4).min(MAX_PENDING_BYTES);
        if self.pending.len() >= streaming_threshold {
            let line = mem::take(&mut self.pending);
            self.process_line(line, output)?;
            self.flush_block(output)?;
        }
        output.flush()
    }

    pub fn finish<W: Write>(&mut self, output: &mut W) -> io::Result<()> {
        self.sanitizer.finish();
        if self.options.markdown {
            if !self.pending.is_empty() {
                let line = mem::take(&mut self.pending);
                self.process_line(line, output)?;
            }
            self.flush_block(output)?;
            self.fence = None;
        } else if self.wrote_any && !self.ends_with_newline {
            writeln!(output)?;
            self.ends_with_newline = true;
        }
        output.flush()
    }

    fn process_line<W: Write>(&mut self, line: String, output: &mut W) -> io::Result<()> {
        if let Some(fence) = &self.fence {
            if fence.closes(&line) {
                self.fence = None;
            } else {
                self.write_code_line(&line, output)?;
            }
            return Ok(());
        }

        if let Some(fence) = Fence::opens(&line) {
            self.flush_block(output)?;
            if !fence.language.is_empty() {
                self.write_line(
                    &[Span::new(
                        format!("code: {}", fence.language),
                        Style::default().dim().cyan(),
                    )],
                    "┌ ",
                    "  ",
                    Style::default().dim().cyan(),
                    output,
                )?;
            }
            self.fence = Some(fence);
            return Ok(());
        }

        if line.trim().is_empty() {
            self.flush_block(output)?;
            writeln!(output)?;
            self.wrote_any = true;
            self.ends_with_newline = true;
            return Ok(());
        }

        self.block_bytes += line.len();
        self.block.push(line);
        if self.block_bytes >= MAX_BLOCK_BYTES {
            self.flush_block(output)?;
        }
        Ok(())
    }

    fn flush_block<W: Write>(&mut self, output: &mut W) -> io::Result<()> {
        if self.block.is_empty() {
            return Ok(());
        }
        let lines = mem::take(&mut self.block);
        self.block_bytes = 0;
        let mut paragraph = Vec::new();
        let mut index = 0;
        while index < lines.len() {
            if let Some(end) = table_extent(&lines, index) {
                self.flush_paragraph(&mut paragraph, output)?;
                self.write_table(&lines[index..end], output)?;
                index = end;
                continue;
            }

            let line = &lines[index];
            if let Some((level, content)) = heading(line) {
                self.flush_paragraph(&mut paragraph, output)?;
                let marker = if level == 1 { "▌ " } else { "▸ " };
                self.write_line(
                    &inline_spans(content),
                    marker,
                    "  ",
                    Style::default().bold().cyan(),
                    output,
                )?;
            } else if let Some((marker, content)) = list_item(line) {
                self.flush_paragraph(&mut paragraph, output)?;
                let continuation = " ".repeat(UnicodeWidthStr::width(marker.as_str()));
                self.write_line(
                    &inline_spans(content),
                    &marker,
                    &continuation,
                    Style::default().green(),
                    output,
                )?;
            } else if let Some(content) = line.trim_start().strip_prefix('>') {
                self.flush_paragraph(&mut paragraph, output)?;
                self.write_line(
                    &inline_spans(content.trim_start()),
                    "│ ",
                    "│ ",
                    Style::default().dim(),
                    output,
                )?;
            } else if is_rule(line) {
                self.flush_paragraph(&mut paragraph, output)?;
                let length = self.options.width.min(40);
                writeln!(output, "{}", "─".repeat(length))?;
                self.wrote_any = true;
                self.ends_with_newline = true;
            } else {
                paragraph.push(line.clone());
            }
            index += 1;
        }
        self.flush_paragraph(&mut paragraph, output)
    }

    fn flush_paragraph<W: Write>(
        &mut self,
        paragraph: &mut Vec<String>,
        output: &mut W,
    ) -> io::Result<()> {
        if paragraph.is_empty() {
            return Ok(());
        }
        let text = paragraph
            .drain(..)
            .map(|line| line.trim().to_owned())
            .collect::<Vec<_>>()
            .join(" ");
        self.write_line(&inline_spans(&text), "", "", Style::default(), output)
    }

    fn write_code_line<W: Write>(&mut self, line: &str, output: &mut W) -> io::Result<()> {
        self.write_styled("│ ", Style::default().dim().cyan(), output)?;
        self.write_styled(line, Style::default().cyan(), output)?;
        writeln!(output)?;
        self.wrote_any = true;
        self.ends_with_newline = true;
        Ok(())
    }

    fn write_line<W: Write>(
        &mut self,
        spans: &[Span],
        first_prefix: &str,
        continuation_prefix: &str,
        prefix_style: Style,
        output: &mut W,
    ) -> io::Result<()> {
        let words = words(spans);
        self.write_styled(first_prefix, prefix_style, output)?;
        let mut column = UnicodeWidthStr::width(first_prefix);
        let continuation_width = UnicodeWidthStr::width(continuation_prefix);
        for (index, word) in words.iter().enumerate() {
            let word_width = word
                .iter()
                .map(|span| visible_width(&span.text))
                .sum::<usize>();
            let separator = usize::from(index > 0 && column > continuation_width);
            if column > continuation_width && column + separator + word_width > self.options.width {
                writeln!(output)?;
                self.write_styled(continuation_prefix, prefix_style, output)?;
                column = continuation_width;
            } else if separator == 1 {
                write!(output, " ")?;
                column += 1;
            }
            for span in word {
                self.write_styled(&span.text, span.style, output)?;
            }
            column += word_width;
        }
        writeln!(output)?;
        self.wrote_any = true;
        self.ends_with_newline = true;
        Ok(())
    }

    fn write_table<W: Write>(&mut self, lines: &[String], output: &mut W) -> io::Result<()> {
        let rows = lines
            .iter()
            .enumerate()
            .filter(|(index, _)| *index != 1)
            .map(|(_, line)| split_table_row(line))
            .collect::<Vec<_>>();
        let columns = rows.first().map(Vec::len).unwrap_or(0);
        if columns == 0 {
            return Ok(());
        }
        if columns.saturating_mul(4).saturating_add(1) > self.options.width {
            for (index, row) in rows.iter().enumerate() {
                let text = row
                    .iter()
                    .map(|cell| plain_inline(cell))
                    .collect::<Vec<_>>()
                    .join(" │ ");
                let style = if index == 0 {
                    Style::default().bold()
                } else {
                    Style::default()
                };
                self.write_line(&[Span::new(text, style)], "│ ", "│ ", style, output)?;
            }
            return Ok(());
        }
        let available = self.options.width.saturating_sub(columns * 3 + 1);
        let per_column = (available / columns).max(3);
        let mut widths = vec![3; columns];
        for row in &rows {
            for (index, cell) in row.iter().take(columns).enumerate() {
                widths[index] = widths[index]
                    .max(visible_width(&plain_inline(cell)))
                    .min(per_column);
            }
        }

        // A border across the table: top, under the header, or bottom.
        let border = |renderer: &Self,
                      output: &mut W,
                      (left, middle, right): (&str, &str, &str)|
         -> io::Result<()> {
            renderer.write_styled(left, Style::default().dim(), output)?;
            for (index, width) in widths.iter().enumerate() {
                renderer.write_styled(&"─".repeat(width + 2), Style::default().dim(), output)?;
                renderer.write_styled(
                    if index + 1 == columns { right } else { middle },
                    Style::default().dim(),
                    output,
                )?;
            }
            writeln!(output)
        };
        border(self, output, ("┌", "┬", "┐"))?;
        for (row_index, row) in rows.iter().enumerate() {
            let wrapped = widths
                .iter()
                .enumerate()
                .map(|(column, width)| {
                    let cell = row.get(column).map(String::as_str).unwrap_or("");
                    wrap_plain(&plain_inline(cell), *width)
                })
                .collect::<Vec<_>>();
            let height = wrapped.iter().map(Vec::len).max().unwrap_or(1);
            let style = if row_index == 0 {
                Style::default().bold()
            } else {
                Style::default()
            };
            for physical_line in 0..height {
                self.write_styled("│", Style::default().dim(), output)?;
                for (column, width) in widths.iter().enumerate() {
                    let cell = wrapped[column]
                        .get(physical_line)
                        .map(String::as_str)
                        .unwrap_or("");
                    let padding = width.saturating_sub(visible_width(cell));
                    write!(output, " ")?;
                    self.write_styled(cell, style, output)?;
                    write!(output, "{} ", " ".repeat(padding))?;
                    self.write_styled("│", Style::default().dim(), output)?;
                }
                writeln!(output)?;
            }
            if row_index == 0 {
                border(self, output, ("├", "┼", "┤"))?;
            }
        }
        border(self, output, ("└", "┴", "┘"))?;
        self.wrote_any = true;
        self.ends_with_newline = true;
        Ok(())
    }

    fn write_styled<W: Write>(&self, text: &str, style: Style, output: &mut W) -> io::Result<()> {
        if text.is_empty() || !self.options.ansi || style.is_plain() {
            return write!(output, "{text}");
        }
        write!(output, "\x1b[{}m{text}\x1b[0m", style.ansi_codes())
    }

    fn note_output(&mut self, text: &str) {
        self.wrote_any = true;
        self.ends_with_newline = text.ends_with('\n');
    }
}

#[derive(Debug, Clone)]
struct Fence {
    marker: char,
    length: usize,
    language: String,
}

impl Fence {
    fn opens(line: &str) -> Option<Self> {
        let trimmed = line.trim_start();
        let marker = trimmed.chars().next()?;
        if marker != '`' && marker != '~' {
            return None;
        }
        let length = trimmed
            .chars()
            .take_while(|character| *character == marker)
            .count();
        if length < 3 {
            return None;
        }
        Some(Self {
            marker,
            length,
            language: trimmed[length..].trim().to_owned(),
        })
    }

    fn closes(&self, line: &str) -> bool {
        let trimmed = line.trim();
        trimmed
            .chars()
            .take_while(|character| *character == self.marker)
            .count()
            >= self.length
            && trimmed.chars().all(|character| character == self.marker)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Style {
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
    dim: bool,
    color: Option<u8>,
}

impl Style {
    fn bold(mut self) -> Self {
        self.bold = true;
        self
    }

    fn italic(mut self) -> Self {
        self.italic = true;
        self
    }

    fn underline(mut self) -> Self {
        self.underline = true;
        self
    }

    fn strike(mut self) -> Self {
        self.strike = true;
        self
    }

    fn dim(mut self) -> Self {
        self.dim = true;
        self
    }

    fn cyan(mut self) -> Self {
        self.color = Some(36);
        self
    }

    fn green(mut self) -> Self {
        self.color = Some(32);
        self
    }

    fn blue(mut self) -> Self {
        self.color = Some(34);
        self
    }

    fn is_plain(self) -> bool {
        self == Self::default()
    }

    fn ansi_codes(self) -> String {
        let mut codes = Vec::new();
        if self.bold {
            codes.push("1");
        }
        if self.dim {
            codes.push("2");
        }
        if self.italic {
            codes.push("3");
        }
        if self.underline {
            codes.push("4");
        }
        if self.strike {
            codes.push("9");
        }
        let color;
        if let Some(value) = self.color {
            color = value.to_string();
            codes.push(&color);
        }
        codes.join(";")
    }
}

#[derive(Debug, Clone)]
struct Span {
    text: String,
    style: Style,
}

impl Span {
    /// A span of `text`, without control characters.
    ///
    /// The input was sanitized before it was parsed, but the Markdown parser
    /// decodes character references afterwards: `&#27;` becomes ESC and
    /// `&#7;` BEL. Whatever the parser hands back is therefore filtered
    /// again here, the one place parsed text becomes output (F35).
    fn new(text: impl Into<String>, style: Style) -> Self {
        let mut text = text.into();
        if text.contains(is_terminal_hazard) {
            text.retain(|character| !is_terminal_hazard(character));
        }
        Self { text, style }
    }
}

fn inline_spans(markdown: &str) -> Vec<Span> {
    let parser = Parser::new_ext(markdown, Options::ENABLE_STRIKETHROUGH);
    let mut spans = Vec::new();
    let mut style = Style::default();
    let mut links = Vec::new();
    for event in parser {
        match event {
            Event::Start(Tag::Emphasis) => style = style.italic(),
            Event::End(TagEnd::Emphasis) => style.italic = false,
            Event::Start(Tag::Strong) => style = style.bold(),
            Event::End(TagEnd::Strong) => style.bold = false,
            Event::Start(Tag::Strikethrough) => style = style.strike(),
            Event::End(TagEnd::Strikethrough) => style.strike = false,
            Event::Start(Tag::Link { dest_url, .. }) => {
                links.push(dest_url.into_string());
                style = style.underline().blue();
            }
            Event::End(TagEnd::Link) => {
                style.underline = false;
                style.color = None;
                if let Some(destination) = links.pop()
                    && !destination.is_empty()
                {
                    spans.push(Span::new(
                        format!(" ({destination})"),
                        Style::default().dim().blue(),
                    ));
                }
            }
            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => {
                spans.push(Span::new(text.into_string(), style));
            }
            Event::Code(code) => {
                spans.push(Span::new(code.into_string(), Style::default().cyan()));
            }
            Event::SoftBreak | Event::HardBreak => {
                spans.push(Span::new(" ", style));
            }
            Event::TaskListMarker(checked) => {
                spans.push(Span::new(if checked { "[x] " } else { "[ ] " }, style))
            }
            Event::FootnoteReference(reference) => {
                spans.push(Span::new(format!("[{reference}]"), style));
            }
            _ => {}
        }
    }
    spans
}

fn plain_inline(markdown: &str) -> String {
    inline_spans(markdown)
        .into_iter()
        .map(|span| span.text)
        .collect()
}

fn words(spans: &[Span]) -> Vec<Vec<Span>> {
    let mut words = Vec::new();
    let mut current: Vec<Span> = Vec::new();
    for span in spans {
        for character in span.text.chars() {
            if character.is_whitespace() {
                if !current.is_empty() {
                    words.push(mem::take(&mut current));
                }
            } else if let Some(last) = current.last_mut().filter(|last| last.style == span.style) {
                last.text.push(character);
            } else {
                current.push(Span::new(character.to_string(), span.style));
            }
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn visible_width(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

fn heading(line: &str) -> Option<(usize, &str)> {
    let trimmed = line.trim_start();
    let level = trimmed
        .chars()
        .take_while(|character| *character == '#')
        .count();
    (1..=6).contains(&level).then(|| {
        trimmed[level..]
            .strip_prefix(' ')
            .map(|content| (level, content))
    })?
}

fn list_item(line: &str) -> Option<(String, &str)> {
    let trimmed = line.trim_start();
    for marker in ["- ", "* ", "+ "] {
        if let Some(content) = trimmed.strip_prefix(marker) {
            return Some(("• ".into(), content));
        }
    }
    let separator = trimmed.find(". ")?;
    let number = &trimmed[..separator];
    if !number.is_empty() && number.chars().all(|character| character.is_ascii_digit()) {
        return Some((format!("{number}. "), &trimmed[separator + 2..]));
    }
    None
}

fn is_rule(line: &str) -> bool {
    let compact = line
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect::<String>();
    let Some(marker) = compact.chars().next() else {
        return false;
    };
    compact.len() >= 3
        && ['-', '*', '_'].contains(&marker)
        && compact.chars().all(|character| character == marker)
}

fn is_table(lines: &[String]) -> bool {
    if lines.len() < 2 {
        return false;
    }
    let header = split_table_row(&lines[0]);
    let delimiter = split_table_row(&lines[1]);
    !header.is_empty()
        && header.len() == delimiter.len()
        && lines[0].contains('|')
        && delimiter.iter().all(|cell| {
            let cell = cell.trim().trim_matches(':');
            cell.len() >= 3 && cell.chars().all(|character| character == '-')
        })
}

fn table_extent(lines: &[String], start: usize) -> Option<usize> {
    let remaining = lines.get(start..)?;
    if !is_table(remaining) {
        return None;
    }
    let columns = split_table_row(&remaining[0]).len();
    let mut end = start + 2;
    while let Some(line) = lines.get(end) {
        if !line.contains('|') || split_table_row(line).len() != columns {
            break;
        }
        end += 1;
    }
    Some(end)
}

fn split_table_row(line: &str) -> Vec<String> {
    line.trim()
        .trim_start_matches('|')
        .trim_end_matches('|')
        .split('|')
        .map(|cell| cell.trim().to_owned())
        .collect()
}

fn wrap_plain(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        let word_width = visible_width(word);
        if word_width > width {
            if !current.is_empty() {
                lines.push(mem::take(&mut current));
            }
            lines.extend(split_at_width(word, width));
        } else if current.is_empty() {
            current.push_str(word);
        } else if visible_width(&current) + 1 + word_width <= width {
            current.push(' ');
            current.push_str(word);
        } else {
            lines.push(mem::replace(&mut current, word.to_owned()));
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

fn split_at_width(word: &str, width: usize) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut current_width = 0;
    for character in word.chars() {
        let character_width = UnicodeWidthChar::width(character).unwrap_or(0);
        if !current.is_empty() && current_width + character_width > width {
            chunks.push(mem::take(&mut current));
            current_width = 0;
        }
        current.push(character);
        current_width += character_width;
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

#[derive(Debug, Clone, Copy, Default)]
enum SanitizeState {
    #[default]
    Ground,
    Escape,
    Csi,
    Osc,
    OscEscape,
    ControlString,
    ControlStringEscape,
}

#[derive(Debug, Default)]
struct TerminalSanitizer {
    state: SanitizeState,
}

/// Remove terminal control sequences from a complete string so it can be
/// printed to a terminal without altering display state. Newlines and tabs are
/// preserved; all other control characters, C1 controls, and ESC/CSI/OSC/DCS
/// sequences are dropped, and so are the characters that reorder or hide the
/// text around them ([`xshell_core::text::is_display_hazard`]).
///
/// Use this for any agent-derived text that bypasses [`AgentRenderer`], such
/// as tool arguments and tool results.
pub fn sanitize_terminal_text(input: &str) -> String {
    let mut sanitizer = TerminalSanitizer::default();
    let clean = sanitizer.push(input);
    sanitizer.finish();
    clean
}

pub use xshell_core::text::escape_for_prompt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewerDescriptor {
    pub id: &'static str,
    pub aliases: &'static [&'static str],
    pub media_types: &'static [&'static str],
    pub extensions: &'static [&'static str],
}

pub struct ViewInput<'a> {
    pub name: &'a str,
    pub media_type: &'a str,
    pub text: &'a str,
}

pub enum ViewerContent {
    TerminalMarkdown(String),
}

pub trait ViewerPlugin: Send + Sync {
    fn descriptor(&self) -> ViewerDescriptor;
    fn render(&self, input: &ViewInput<'_>) -> Result<ViewerContent>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedView {
    pub viewer_id: String,
    /// Stable presentation class used by controller-side display policy.
    /// More specific viewer policy may override this class policy.
    pub media_class: String,
    pub bytes: Vec<u8>,
}

pub struct ViewerRegistry {
    viewers: Vec<Box<dyn ViewerPlugin>>,
}

impl ViewerRegistry {
    pub fn with_builtins() -> Self {
        Self {
            viewers: vec![Box::new(MarkdownViewer), Box::new(RestructuredTextViewer)],
        }
    }

    pub fn register(&mut self, viewer: Box<dyn ViewerPlugin>) {
        self.viewers.push(viewer);
    }

    pub fn render(
        &self,
        input: &ViewInput<'_>,
        requested_viewer: Option<&str>,
        options: RenderOptions,
    ) -> Result<RenderedView> {
        let viewer = match requested_viewer {
            Some(requested) => self
                .viewers
                .iter()
                .find(|viewer| viewer_matches_id(viewer.descriptor(), requested))
                .with_context(|| format!("unknown viewer {requested:?}"))?,
            None => self
                .viewers
                .iter()
                .find(|viewer| viewer_supports(viewer.descriptor(), input))
                .with_context(|| {
                    format!(
                        "no viewer supports {} ({})",
                        input.name,
                        if input.media_type.is_empty() {
                            "unknown media type"
                        } else {
                            input.media_type
                        }
                    )
                })?,
        };
        let descriptor = viewer.descriptor();
        let content = viewer.render(input)?;
        let mut bytes = Vec::new();
        let media_class = match content {
            ViewerContent::TerminalMarkdown(markdown) => {
                let mut renderer = AgentRenderer::new(options);
                renderer.push(&markdown, &mut bytes)?;
                renderer.finish(&mut bytes)?;
                "text"
            }
        };
        Ok(RenderedView {
            viewer_id: descriptor.id.into(),
            media_class: media_class.into(),
            bytes,
        })
    }

    pub fn descriptors(&self) -> Vec<ViewerDescriptor> {
        self.viewers
            .iter()
            .map(|viewer| viewer.descriptor())
            .collect()
    }
}

impl Default for ViewerRegistry {
    fn default() -> Self {
        Self::with_builtins()
    }
}

fn viewer_matches_id(descriptor: ViewerDescriptor, requested: &str) -> bool {
    descriptor.id.eq_ignore_ascii_case(requested)
        || descriptor
            .aliases
            .iter()
            .any(|alias| alias.eq_ignore_ascii_case(requested))
}

fn viewer_supports(descriptor: ViewerDescriptor, input: &ViewInput<'_>) -> bool {
    if descriptor
        .media_types
        .iter()
        .any(|media_type| media_type.eq_ignore_ascii_case(input.media_type))
    {
        return true;
    }
    let extension = Path::new(input.name)
        .extension()
        .and_then(|extension| extension.to_str());
    extension.is_some_and(|extension| {
        descriptor
            .extensions
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(extension))
    })
}

struct MarkdownViewer;

impl ViewerPlugin for MarkdownViewer {
    fn descriptor(&self) -> ViewerDescriptor {
        ViewerDescriptor {
            id: "markdown",
            aliases: &["md"],
            media_types: &["text/markdown", "text/x-markdown"],
            extensions: &["md", "markdown", "mdown", "mkd"],
        }
    }

    fn render(&self, input: &ViewInput<'_>) -> Result<ViewerContent> {
        Ok(ViewerContent::TerminalMarkdown(input.text.to_owned()))
    }
}

struct RestructuredTextViewer;

impl ViewerPlugin for RestructuredTextViewer {
    fn descriptor(&self) -> ViewerDescriptor {
        ViewerDescriptor {
            id: "rst",
            aliases: &["restructuredtext", "restructured-text"],
            media_types: &["text/x-rst", "text/prs.fallenstein.rst"],
            extensions: &["rst", "rest"],
        }
    }

    fn render(&self, input: &ViewInput<'_>) -> Result<ViewerContent> {
        Ok(ViewerContent::TerminalMarkdown(rst_to_markdown(input.text)))
    }
}

fn rst_to_markdown(source: &str) -> String {
    let lines = source.lines().collect::<Vec<_>>();
    let mut markdown = String::with_capacity(source.len());
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        if let Some(level) = lines
            .get(index + 1)
            .and_then(|underline| rst_heading_level(line, underline))
        {
            markdown.push_str(&"#".repeat(level));
            markdown.push(' ');
            markdown.push_str(&rst_inline(line.trim()));
            markdown.push_str("\n\n");
            index += 2;
            continue;
        }

        if let Some(language) = line
            .trim_start()
            .strip_prefix(".. code-block::")
            .or_else(|| line.trim_start().strip_prefix(".. code::"))
        {
            index += 1;
            while lines.get(index).is_some_and(|line| line.trim().is_empty()) {
                index += 1;
            }
            let (code, next) = take_indented_block(&lines, index);
            let fence = markdown_fence(&code);
            markdown.push_str(&fence);
            markdown.push_str(language.trim());
            markdown.push('\n');
            markdown.push_str(&code);
            if !code.ends_with('\n') {
                markdown.push('\n');
            }
            markdown.push_str(&fence);
            markdown.push_str("\n\n");
            index = next;
            continue;
        }

        if line.trim_end().ends_with("::") {
            let mut content_start = index + 1;
            while lines
                .get(content_start)
                .is_some_and(|line| line.trim().is_empty())
            {
                content_start += 1;
            }
            if lines
                .get(content_start)
                .is_some_and(|line| is_indented(line))
            {
                let introduction = line.trim_end().trim_end_matches(':');
                if !introduction.is_empty() {
                    markdown.push_str(&rst_inline(introduction));
                    markdown.push_str("\n\n");
                }
                let (code, next) = take_indented_block(&lines, content_start);
                let fence = markdown_fence(&code);
                markdown.push_str(&fence);
                markdown.push('\n');
                markdown.push_str(&code);
                if !code.ends_with('\n') {
                    markdown.push('\n');
                }
                markdown.push_str(&fence);
                markdown.push_str("\n\n");
                index = next;
                continue;
            }
        }

        markdown.push_str(&rst_inline(line));
        markdown.push('\n');
        index += 1;
    }
    markdown
}

fn rst_heading_level(title: &str, underline: &str) -> Option<usize> {
    if title.trim().is_empty() || visible_width(underline.trim()) < visible_width(title.trim()) {
        return None;
    }
    let marker = underline.trim().chars().next()?;
    if !underline
        .trim()
        .chars()
        .all(|character| character == marker)
    {
        return None;
    }
    match marker {
        '=' => Some(1),
        '-' => Some(2),
        '~' | '^' | '"' => Some(3),
        _ => None,
    }
}

fn rst_inline(line: &str) -> String {
    let mut converted = line.replace("``", "`");
    while let Some(label_start) = converted.find('`') {
        let rest = &converted[label_start + 1..];
        let Some(target_start) = rest.find(" <") else {
            break;
        };
        let Some(end) = rest[target_start + 2..].find(">`_") else {
            break;
        };
        let label = &rest[..target_start];
        let target_end = target_start + 2 + end;
        let target = &rest[target_start + 2..target_end];
        let matched_end = label_start + 1 + target_end + 3;
        converted.replace_range(label_start..matched_end, &format!("[{label}]({target})"));
    }
    converted
}

fn is_indented(line: &str) -> bool {
    line.starts_with("   ") || line.starts_with('\t')
}

fn take_indented_block(lines: &[&str], start: usize) -> (String, usize) {
    let mut content = String::new();
    let mut index = start;
    while let Some(line) = lines.get(index) {
        if line.trim().is_empty() {
            content.push('\n');
            index += 1;
            continue;
        }
        if !is_indented(line) {
            break;
        }
        content.push_str(
            line.strip_prefix("   ")
                .unwrap_or_else(|| line.trim_start_matches('\t')),
        );
        content.push('\n');
        index += 1;
    }
    (content, index)
}

fn markdown_fence(code: &str) -> String {
    let longest = code
        .split(|character| character != '`')
        .map(str::len)
        .max()
        .unwrap_or(0);
    "`".repeat(longest.saturating_add(1).max(3))
}

impl TerminalSanitizer {
    fn push(&mut self, input: &str) -> String {
        let mut clean = String::with_capacity(input.len());
        for character in input.chars() {
            match self.state {
                SanitizeState::Ground => match character {
                    '\n' | '\t' => clean.push(character),
                    '\u{1b}' => self.state = SanitizeState::Escape,
                    '\u{9b}' => self.state = SanitizeState::Csi,
                    '\u{9d}' => self.state = SanitizeState::Osc,
                    '\u{90}' | '\u{98}' | '\u{9e}' | '\u{9f}' => {
                        self.state = SanitizeState::ControlString;
                    }
                    value if !value.is_control() && !is_display_hazard(value) => {
                        clean.push(value);
                    }
                    _ => {}
                },
                SanitizeState::Escape => {
                    self.state = match character {
                        '[' => SanitizeState::Csi,
                        ']' => SanitizeState::Osc,
                        'P' | 'X' | '^' | '_' => SanitizeState::ControlString,
                        _ => SanitizeState::Ground,
                    };
                }
                SanitizeState::Csi => {
                    if ('@'..='~').contains(&character) {
                        self.state = SanitizeState::Ground;
                    }
                }
                SanitizeState::Osc => match character {
                    '\u{7}' => self.state = SanitizeState::Ground,
                    '\u{1b}' => self.state = SanitizeState::OscEscape,
                    _ => {}
                },
                SanitizeState::OscEscape => {
                    self.state = if character == '\\' {
                        SanitizeState::Ground
                    } else {
                        SanitizeState::Osc
                    };
                }
                SanitizeState::ControlString => {
                    if character == '\u{1b}' {
                        self.state = SanitizeState::ControlStringEscape;
                    }
                }
                SanitizeState::ControlStringEscape => {
                    self.state = if character == '\\' {
                        SanitizeState::Ground
                    } else {
                        SanitizeState::ControlString
                    };
                }
            }
        }
        clean
    }

    fn finish(&mut self) {
        self.state = SanitizeState::Ground;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(markdown: bool, ansi: bool, width: usize) -> RenderOptions {
        RenderOptions {
            markdown,
            ansi,
            width,
        }
    }

    /// M-13: a large document of short lines is rendered in time linear in
    /// its size. Removing each line from the front of the buffer takes
    /// minutes here.
    #[test]
    fn m13_many_short_lines_render_in_linear_time() {
        let document = "\n".repeat(4 * 1024 * 1024);
        let started = std::time::Instant::now();
        let mut output = Vec::new();
        let mut renderer = AgentRenderer::new(options(true, false, 80));
        renderer.push(&document, &mut output).unwrap();
        renderer.finish(&mut output).unwrap();
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(30),
            "4 MiB of empty lines took {elapsed:?}"
        );
    }

    /// M-13: a document gives the same output whole as in pieces.
    #[test]
    fn m13_a_document_renders_the_same_whole_as_in_pieces() {
        let document = "# Title\n\nsome *text* here\n\n- one\n- two\n\n".repeat(2000);
        let mut whole = Vec::new();
        let mut renderer = AgentRenderer::new(options(true, false, 80));
        renderer.push(&document, &mut whole).unwrap();
        renderer.finish(&mut whole).unwrap();
        assert!(!whole.is_empty());

        for size in [1, 7, 4096] {
            let mut pieces = Vec::new();
            let mut renderer = AgentRenderer::new(options(true, false, 80));
            for piece in document.as_bytes().chunks(size) {
                renderer
                    .push(std::str::from_utf8(piece).unwrap(), &mut pieces)
                    .unwrap();
            }
            renderer.finish(&mut pieces).unwrap();
            assert_eq!(whole, pieces, "in pieces of {size}");
        }
    }

    /// A write that fails part way leaves the unprocessed lines pending.
    #[test]
    fn m13_a_failed_write_keeps_the_lines_not_yet_processed() {
        struct FailAfter(usize);
        impl Write for FailAfter {
            fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
                if self.0 == 0 {
                    return Err(io::Error::other("closed"));
                }
                self.0 -= 1;
                Ok(buffer.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut renderer = AgentRenderer::new(options(true, false, 80));
        let mut output = FailAfter(1);
        let error = renderer.push("one\n\ntwo\n\nthree\n\nfour", &mut output);
        assert!(error.is_err());
        assert!(renderer.pending.ends_with("four"), "{:?}", renderer.pending);
        assert!(!renderer.pending.contains("one"), "{:?}", renderer.pending);
    }

    #[test]
    fn resolves_auto_modes_and_honors_no_color() {
        let config = RenderingConfig::default();
        let interactive = RenderOptions::resolve_for(&config, None, None, true, false, 90).unwrap();
        assert_eq!(interactive, options(true, true, 90));

        let redirected = RenderOptions::resolve_for(&config, None, None, false, false, 90).unwrap();
        assert_eq!(redirected, options(false, false, 90));

        let no_color = RenderOptions::resolve_for(
            &config,
            Some(OutputMode::Always),
            Some(OutputMode::Always),
            true,
            true,
            90,
        )
        .unwrap();
        assert_eq!(no_color, options(true, false, 90));
    }

    #[test]
    fn renders_fragmented_markdown_blocks_at_a_fixed_width() {
        let mut renderer = AgentRenderer::new(options(true, false, 24));
        let mut output = Vec::new();
        renderer.push("# Res", &mut output).unwrap();
        assert!(output.is_empty());
        renderer
            .push(
                "ult\n\nA paragraph with **bold words** that wraps.\n\n- one\n- two\n",
                &mut output,
            )
            .unwrap();
        renderer.finish(&mut output).unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "▌ Result\n\nA paragraph with bold\nwords that wraps.\n\n• one\n• two\n"
        );
    }

    #[test]
    fn long_unterminated_paragraphs_stream_before_response_end() {
        let mut renderer = AgentRenderer::new(options(true, false, 20));
        let mut output = Vec::new();
        renderer.push(&"word ".repeat(20), &mut output).unwrap();
        assert!(!output.is_empty());
        renderer.finish(&mut output).unwrap();
    }

    #[test]
    fn renders_code_and_tables_without_rewriting_raw_content() {
        let mut renderer = AgentRenderer::new(options(true, false, 60));
        let mut output = Vec::new();
        renderer
            .push(
                "```rust\nfn main() {}\n```\n\n| Name | Value |\n| --- | --- |\n| bee | 3 |",
                &mut output,
            )
            .unwrap();
        renderer.finish(&mut output).unwrap();
        let rendered = String::from_utf8(output).unwrap();
        assert!(rendered.contains("┌ code: rust\n│ fn main() {}\n"));
        assert!(rendered.contains("│ Name"));
        assert!(rendered.contains("│ bee"));
        assert!(!rendered.contains("```"));
    }

    #[test]
    fn recognizes_a_table_immediately_after_a_heading_and_wraps_cells() {
        let mut renderer = AgentRenderer::new(options(true, false, 72));
        let mut output = Vec::new();
        renderer
            .push(
                "### 📋 Not Yet Implemented (Future Phases)\n| Feature | Target Phase | Notes |\n|---|---|---|\n| CAD/Artifact Viewer | Phase 2 | F3D renderer plugin, content-addressed staging, multimodal attachment |\n| Remote Bootstrap | Phase 3 | Signed releases, launchd/systemd packaging, reconnect supervision |",
                &mut output,
            )
            .unwrap();
        renderer.finish(&mut output).unwrap();

        let rendered = String::from_utf8(output).unwrap();
        assert!(rendered.starts_with("▸ 📋 Not Yet Implemented (Future Phases)\n┌"));
        assert!(rendered.contains("├"));
        // The table is closed at the top and the bottom.
        assert!(rendered.trim_end().ends_with('┘'), "{rendered}");
        assert!(!rendered.contains("|---|"));
        for expected in [
            "CAD/Artifact",
            "Viewer",
            "content-addressed",
            "multimodal",
            "attachment",
            "launchd/systemd",
            "supervision",
        ] {
            assert!(
                rendered.contains(expected),
                "missing {expected:?}:\n{rendered}"
            );
        }
        assert!(rendered.lines().all(|line| visible_width(line) <= 72));
    }

    #[test]
    fn very_wide_tables_fall_back_without_exceeding_terminal_width() {
        let mut renderer = AgentRenderer::new(options(true, false, 20));
        let mut output = Vec::new();
        renderer
            .push(
                "| A | B | C | D | E |\n| --- | --- | --- | --- | --- |\n| 1 | 2 | 3 | 4 | 5 |",
                &mut output,
            )
            .unwrap();
        renderer.finish(&mut output).unwrap();
        let rendered = String::from_utf8(output).unwrap();
        assert!(rendered.lines().all(|line| visible_width(line) <= 20));
    }

    #[test]
    fn strips_fragmented_terminal_control_sequences_in_all_modes() {
        for markdown in [false, true] {
            let mut renderer = AgentRenderer::new(options(markdown, false, 80));
            let mut output = Vec::new();
            renderer.push("safe\x1b]0;stolen", &mut output).unwrap();
            renderer
                .push(" title\x1b\\ text\x1b[31", &mut output)
                .unwrap();
            renderer.push("m red\u{7}\n", &mut output).unwrap();
            renderer.finish(&mut output).unwrap();
            assert_eq!(String::from_utf8(output).unwrap(), "safe text red\n");
        }
    }

    #[test]
    fn f35_character_references_cannot_produce_control_characters() {
        // The parser decodes these after the input was sanitized.
        let hostile = "Looks tidy.&#27;[8m hidden &#x1b;]52;c;cGF3bmVk&#7; **bold&#27;[2J** \
[link&#155;2J](http://h/&#27;x) &#8;&#127;&#133; `&#27;[8m`\n\n# Title&#27;[8m\n\n- item&#27;[8m\n";
        for ansi in [true, false] {
            let mut renderer = AgentRenderer::new(RenderOptions {
                markdown: true,
                ansi,
                width: 80,
            });
            let mut output = Vec::new();
            renderer.push(hostile, &mut output).unwrap();
            renderer.finish(&mut output).unwrap();
            let text = String::from_utf8(output).unwrap();
            // The renderer's own styling is the only source of ESC, and it
            // writes SGR sequences only.
            let mut rest = text.as_str();
            while let Some(escape) = rest.find('\u{1b}') {
                assert!(ansi, "ESC without color: {text:?}");
                let sequence = &rest[escape + 1..];
                let end = sequence.find('m').expect("an SGR sequence");
                assert!(
                    sequence.starts_with('[')
                        && sequence[1..end]
                            .chars()
                            .all(|c| c.is_ascii_digit() || c == ';'),
                    "not an SGR sequence: {text:?}"
                );
                assert_ne!(&sequence[..=end], "[8m", "concealed: {text:?}");
                rest = &sequence[end..];
            }
            assert!(
                !text
                    .chars()
                    .any(|c| c.is_control() && !matches!(c, '\n' | '\t' | '\u{1b}')),
                "{text:?}"
            );
            // The printable remainder of each sequence stays, as text.
            assert!(
                text.contains("Looks tidy.[8m hidden ]52;c;cGF3bmVk"),
                "{text:?}"
            );
            // A code span keeps the reference as written.
            assert!(text.contains("&#27;[8m"), "{text:?}");
        }
    }

    #[test]
    fn sanitize_terminal_text_strips_sequences_and_keeps_layout() {
        let input = "echo ok\x1b[2K\rrm -rf /\n\ttab\x1b]8;;http://x\x1b\\link\x1b]8;;\x1b\\";
        assert_eq!(sanitize_terminal_text(input), "echo okrm -rf /\n\ttablink");
    }

    #[test]
    fn f22_text_that_reorders_or_hides_is_removed_from_running_text() {
        // An override that would show "exe.png" for a name ending "gnp.exe",
        // an isolate, a line separator and a tag character.
        let input = "open \u{202e}gnp.exe\u{2066} now\u{2028}\u{e0041}";
        assert_eq!(sanitize_terminal_text(input), "open gnp.exe now");
        // Joiners, directional marks and variation selectors are ordinary text.
        let kept = "👩\u{200d}💻 ❤\u{fe0f} \u{200f}عربى";
        assert_eq!(sanitize_terminal_text(kept), kept);

        // The renderer applies the same rule, and a character reference
        // cannot bring such a character back.
        for markdown in [true, false] {
            let mut renderer = AgentRenderer::new(options(markdown, false, 80));
            let mut output = Vec::new();
            renderer
                .push("safe \u{202e}text &#x202e;&#x2066;here\n", &mut output)
                .unwrap();
            renderer.finish(&mut output).unwrap();
            let text = String::from_utf8(output).unwrap();
            assert!(
                !text.contains(['\u{202e}', '\u{2066}']),
                "markdown={markdown}: {text:?}"
            );
            assert!(text.contains("safe text"), "{text:?}");
        }
    }

    #[test]
    fn escape_for_prompt_makes_every_byte_visible_on_one_line() {
        let input = "echo ok\x1b[2K\r\nrm -rf /\t\u{202e}gnp.exe\\";
        let escaped = escape_for_prompt(input);
        assert!(!escaped.contains('\n'));
        assert!(!escaped.contains('\r'));
        assert!(!escaped.contains('\u{1b}'));
        assert_eq!(
            escaped,
            "echo ok\\u{1b}[2K\\u{d}\\nrm -rf /\\t\\u{202e}gnp.exe\\\\"
        );
        assert_eq!(escape_for_prompt("plain text"), "plain text");
    }

    /// The property the approval prompt must satisfy: two different inputs
    /// never render identically, and the printable payload survives verbatim.
    /// Stripping terminal sequences (as `sanitize_terminal_text` does for
    /// display) violates this, because a shell does not parse them.
    #[test]
    fn approval_escaping_is_injective_and_never_drops_printable_bytes() {
        let payload = "printf HIDDEN; #";
        let wrappers: [(&str, &str); 6] = [
            ("", ""),
            ("\x1b]0;", "\x07"),    // OSC ... BEL
            ("\x1b]8;;", "\x1b\\"), // OSC hyperlink ... ST
            ("\x1bP", "\x1b\\"),    // DCS ... ST
            ("\x1b[", "m"),         // CSI
            ("\u{9d}", "\u{9c}"),   // C1 OSC ... C1 ST
        ];
        let mut seen = std::collections::HashSet::new();
        for (open, close) in wrappers {
            let input = format!(": {open}{payload}{close}");
            let escaped = escape_for_prompt(&input);
            assert!(
                escaped.contains(payload),
                "payload lost inside {open:?}..{close:?}: {escaped:?}"
            );
            assert!(
                escaped
                    .chars()
                    .all(|c| !c.is_control() && !xshell_core::text::is_invisible_format(c)),
                "unescaped control in {escaped:?}"
            );
            assert!(seen.insert(escaped.clone()), "collision for {input:?}");
        }
        // And the sanitizer, by contrast, DOES drop the payload — which is why
        // it must never be used for the approval prompt.
        assert!(!sanitize_terminal_text(": \x1b]0;printf HIDDEN; #\x07").contains("HIDDEN"));
    }

    #[test]
    fn approval_escaping_preserves_printable_shell_syntax_inside_osc() {
        let input = ": \x1b]0; printf HIDDEN; #\x07";
        assert_eq!(
            escape_for_prompt(input),
            ": \\u{1b}]0; printf HIDDEN; #\\u{7}"
        );
    }

    #[test]
    fn rejects_unreasonable_configured_widths() {
        let config = RenderingConfig {
            width: Some(10),
            ..RenderingConfig::default()
        };
        assert!(RenderOptions::resolve_for(&config, None, None, true, false, 80).is_err());
    }

    #[test]
    fn registry_selects_markdown_by_extension_or_explicit_override() {
        let registry = ViewerRegistry::with_builtins();
        let markdown = "# Viewer\n\n- one\n- two";
        let detected = registry
            .render(
                &ViewInput {
                    name: "README.md",
                    media_type: "text/markdown",
                    text: markdown,
                },
                None,
                options(true, false, 60),
            )
            .unwrap();
        assert_eq!(detected.viewer_id, "markdown");
        assert_eq!(detected.media_class, "text");
        assert!(
            String::from_utf8(detected.bytes)
                .unwrap()
                .contains("▌ Viewer")
        );

        let explicit = registry
            .render(
                &ViewInput {
                    name: "README.unknown",
                    media_type: "text/plain",
                    text: markdown,
                },
                Some("md"),
                options(true, false, 60),
            )
            .unwrap();
        assert_eq!(explicit.viewer_id, "markdown");
    }

    #[test]
    fn rst_viewer_converts_headings_links_and_code_blocks() {
        let source = "Title\n=====\n\nSee `the docs <https://example.test/docs>`_.\n\n.. code-block:: python\n\n   print('bee')\n";
        let rendered = ViewerRegistry::with_builtins()
            .render(
                &ViewInput {
                    name: "guide.rst",
                    media_type: "text/x-rst",
                    text: source,
                },
                None,
                options(true, false, 72),
            )
            .unwrap();
        let text = String::from_utf8(rendered.bytes).unwrap();
        assert_eq!(rendered.viewer_id, "rst");
        assert!(text.contains("▌ Title"));
        assert!(text.contains("the docs (https://example.test/docs)"));
        assert!(text.contains("┌ code: python"));
        assert!(text.contains("│ print('bee')"));
    }

    // Full-document coverage for the Markdown renderer, driven by
    // fixtures/test-markdown-rendering.md. Embedded with include_str! so a
    // moved or deleted fixture breaks the build instead of silently dropping
    // this coverage. These tests assert structural invariants (every construct
    // present and legible), not byte-for-byte output, so cosmetic changes to
    // markers, borders, or wrapping do not churn them.
    const MARKDOWN_FIXTURE: &str = include_str!("../../../fixtures/test-markdown-rendering.md");

    fn render_fixture_at(width: usize) -> String {
        let mut renderer = AgentRenderer::new(options(true, false, width));
        let mut output = Vec::new();
        renderer.push(MARKDOWN_FIXTURE, &mut output).unwrap();
        renderer.finish(&mut output).unwrap();
        String::from_utf8(output).unwrap()
    }

    /// Source lines inside ``` fences: the one content class the renderer must
    /// never re-wrap, used to exempt them from width assertions.
    fn fixture_fenced_lines() -> Vec<String> {
        let mut inside = false;
        MARKDOWN_FIXTURE
            .lines()
            .filter_map(|line| {
                if line.trim_start().starts_with("```") {
                    inside = !inside;
                    return None;
                }
                inside.then(|| line.to_owned())
            })
            .collect()
    }

    #[test]
    fn renders_every_construct_in_the_markdown_fixture() {
        let text = render_fixture_at(200);
        let lines: Vec<&str> = text.lines().collect();

        // Headings, in both levels and the h1 form.
        assert!(text.contains("▌ xshell Markdown Rendering Test Suite"));
        assert!(text.contains("▸ Paragraphs and Text Formatting"));
        assert!(text.contains("▸ 2.1 Unordered List"));

        // Lists: bullets at every source depth and a decimal sequence.
        assert!(text.contains("• Alpha component"));
        assert!(text.contains("• Sub-item bravo-one"));
        assert!(text.contains("• Nested sub-item"));
        assert!(text.contains("1. Initialize the session daemon"));
        assert!(text.contains("5. Await approval or stream response"));

        // Quotes keep a visible marker; the horizontal rule stays a rule.
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with('│') && l.contains("single-line rendering")),
            "blockquote text lost its marker"
        );
        assert!(lines.iter().any(|l| l.starts_with("────")), "rule missing");

        // Links resolve to label plus destination; inline styles resolve to
        // text without leaking Markdown syntax.
        assert!(text.contains("xshell specification (xshell-specification.md)"));
        assert!(
            text.contains("A single paragraph with bold, italic, strikethrough, and inline code.")
        );
        assert!(!text.contains("**"), "bold markers leaked");
        assert!(!text.contains("~~"), "strikethrough markers leaked");
        assert!(!text.contains("```"), "fence markers leaked");
        assert!(
            !text.contains("`inline code`"),
            "inline code kept its backticks"
        );

        // Fenced code: labeled fences announce their language and bodies stay
        // verbatim, while an unlabeled fence still renders its content.
        assert!(text.contains("┌ code: rust"));
        assert!(text.contains("┌ code: toml"));
        assert!(text.contains("┌ code: bash"));
        assert!(text.contains("pub async fn classify_input(line: &str) -> InputForm {"));
        assert!(text.contains("This is a plain fenced block with no language tag."));

        // Tables: bordered, with cell content contiguous when there is room.
        assert!(text.contains("Session State"));
        assert!(text.contains("├──"));
        for cell in [
            "multi-user",
            "role-based",
            "openai-compatible",
            "Secret Service",
            "ycpkg",
            "openrc / systemd",
        ] {
            assert!(text.contains(cell), "table cell {cell:?} not contiguous");
        }
    }

    #[test]
    fn fixture_prose_wraps_to_width_while_code_stays_verbatim() {
        let width = 60;
        let text = render_fixture_at(width);
        let code = fixture_fenced_lines();

        for line in text.lines() {
            let is_code_body = line.starts_with('│')
                && code
                    .iter()
                    .any(|src| !src.trim().is_empty() && line.contains(src.trim_end()));
            if is_code_body {
                continue;
            }
            assert!(
                visible_width(line) <= width,
                "non-code line exceeds width {width}: {}",
                visible_width(line)
            );
        }

        // The longest fenced line must survive intact rather than re-wrap.
        let longest = code
            .iter()
            .filter(|l| !l.trim().is_empty())
            .max_by_key(|l| visible_width(l))
            .expect("fixture has fenced code");
        assert!(
            visible_width(longest) > width,
            "fixture needs an over-wide code line"
        );
        assert!(
            text.contains(longest.trim_end()),
            "long code line was wrapped"
        );
    }

    // The three tests below pin *known defects* found by the fixture, not
    // desired behavior. Each links the issue tracking the fix; when that fix
    // lands, update the test to assert the corrected rendering.

    #[test]
    fn characterizes_nested_blockquote_flattening() {
        // Known defect, tracked in #64. Assert the flattening so the test
        // fails (and reminds us) once nested depth renders correctly.
        let text = render_fixture_at(200);
        let outer = text
            .lines()
            .find(|l| l.contains("Here is a blockquote that contains inline code"))
            .expect("outer quote missing");
        let inner = text
            .lines()
            .find(|l| l.contains("This is a nested blockquote inside the outer blockquote"))
            .expect("inner quote missing");
        let prefix = |line: &str| -> String {
            line.chars().take_while(|&c| c == '│' || c == ' ').collect()
        };
        assert_eq!(
            prefix(outer),
            prefix(inner),
            "quote prefixes now differ by depth; update this test with the fix"
        );
        assert!(
            !text.contains("│ │"),
            "nesting now renders a second marker; update this test with the fix"
        );
    }

    #[test]
    fn characterizes_table_word_splitting_at_narrow_widths() {
        // Known defect, tracked in #65. Splitting stops being universal once
        // column budgets respect unbreakable words.
        let text = render_fixture_at(60);
        // Long phrases and ordinary single words both split at this width.
        for (whole, fragment) in [
            ("multi-user", "multi-us"),
            ("ephemeral", "ephemera"),
            ("Transport", "Transpor"),
        ] {
            assert!(
                !text.contains(whole),
                "{whole:?} is now contiguous; update this test with the fix"
            );
            assert!(text.contains(fragment), "expected {fragment:?} missing");
        }
    }

    #[test]
    fn characterizes_heading_ordered_marker_loss() {
        // Known defect, tracked in #66. Headings should keep authored text.
        let text = render_fixture_at(200);
        assert!(
            !text.contains("▸ 1. Paragraphs"),
            "heading numbering survives; update this test with the fix"
        );
        assert!(text.contains("▸ Paragraphs and Text Formatting"));
        // A dotted subsection is not a list marker and keeps its text.
        assert!(text.contains("▸ 2.1 Unordered List"));
    }
}
