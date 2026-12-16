use pulldown_cmark::{CodeBlockKind, Event, LinkType, Options, Parser, Tag, TagEnd};
use ratatui::{
    style::{Color, Style, Stylize},
    text::{Line, Span},
};
use unicode_width::UnicodeWidthStr;

use crate::{
    highlight,
    transcript::{clean_char, wrap_line},
    view::{DIM, GOLD, INK},
};

#[derive(Default)]
struct Row {
    text: String,
    runs: Vec<(usize, Style)>,
}

impl Row {
    fn push(&mut self, text: &str, style: Style) {
        if text.is_empty() {
            return;
        }
        for ch in text.chars() {
            if ch == '\t' {
                self.text.push_str("    ");
            } else {
                self.text.push(clean_char(ch));
            }
        }
        if let Some((end, previous)) = self.runs.last_mut()
            && *previous == style
        {
            *end = self.text.len();
        } else {
            self.runs.push((self.text.len(), style));
        }
    }

    fn flush(&mut self, lines: &mut Vec<Line<'static>>, width: usize, prefix: &mut Prefix) {
        if self.text.is_empty() {
            return;
        }
        let mut offset = 0;
        let mut runs = self.runs.drain(..).peekable();
        wrap_line(&self.text, prefix.available(width), |row| {
            let limit = offset + row.len();
            if offset > 0 && !prefix.in_code() {
                offset += row.len() - row.trim_start_matches(' ').len();
                while runs.peek().is_some_and(|(end, _)| *end <= offset) {
                    runs.next();
                }
                if offset == limit {
                    return;
                }
            }
            let mut line = prefix.line(width);
            while offset < limit {
                let &(end, style) = runs.peek().unwrap();
                let next = end.min(limit);
                line.push_span(Span::styled(self.text[offset..next].to_owned(), style));
                offset = next;
                if offset == end {
                    runs.next();
                }
            }
            lines.push(line);
        });
        self.text.clear();
    }
}

enum Marker {
    Item(String),
    Indent(usize),
    Quote,
    Code,
}

impl Marker {
    fn width(&self) -> usize {
        match self {
            Self::Item(text) => text.width(),
            Self::Indent(width) => *width,
            Self::Quote | Self::Code => 2,
        }
    }
}

#[derive(Default)]
struct Prefix(Vec<Marker>);

impl Prefix {
    fn in_code(&self) -> bool {
        matches!(self.0.last(), Some(Marker::Code))
    }

    fn available(&self, width: usize) -> usize {
        width
            .saturating_sub(self.0.iter().map(Marker::width).sum())
            .max(1)
    }

    fn line(&mut self, width: usize) -> Line<'static> {
        let mut line = Line::default();
        let mut remaining = width.saturating_sub(1);
        for marker in &mut self.0 {
            let size = marker.width();
            if size > remaining {
                break;
            }
            remaining -= size;
            line.push_span(match marker {
                Marker::Item(text) => {
                    let bullet = std::mem::take(text).fg(GOLD);
                    *marker = Marker::Indent(size);
                    bullet
                }
                Marker::Indent(size) => Span::raw(" ".repeat(*size)),
                Marker::Quote | Marker::Code => "│ ".fg(DIM),
            });
        }
        line
    }
}

fn render_code(
    lines: &mut Vec<Line<'static>>,
    width: usize,
    prefix: &mut Prefix,
    label: &str,
    code: &str,
) {
    let mut row = Row::default();
    row.push(label, Style::new().fg(DIM));
    row.flush(lines, width, prefix);
    prefix.0.push(Marker::Code);
    for token in highlight::spans(label, code) {
        for piece in token.content.split_inclusive('\n') {
            row.push(piece.trim_end_matches('\n'), token.style);
            if piece.ends_with('\n') {
                if row.text.is_empty() {
                    lines.push(prefix.line(width));
                } else {
                    row.flush(lines, width, prefix);
                }
            }
        }
    }
    row.flush(lines, width, prefix);
    prefix.0.pop();
}

pub fn render(lines: &mut Vec<Line<'static>>, source: &str, width: usize) {
    let options = Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut events = Parser::new_ext(source, options).into_offset_iter();
    let mut row = Row::default();
    let mut prefix = Prefix::default();
    let mut lists = Vec::new();
    let mut links = Vec::new();
    let mut styles = Vec::new();
    let mut style = Style::new().fg(INK);
    let start = lines.len();

    while let Some((event, range)) = events.next() {
        if matches!(
            event,
            Event::Start(
                Tag::Paragraph
                    | Tag::Heading { .. }
                    | Tag::BlockQuote(_)
                    | Tag::List(_)
                    | Tag::Item
                    | Tag::CodeBlock(_)
                    | Tag::HtmlBlock
            ) | Event::Rule
        ) {
            row.flush(lines, width, &mut prefix);
            if lines.len() > start
                && !lines.last().unwrap().spans.is_empty()
                && blank_before(&source[..range.start])
            {
                lines.push(Line::default());
            }
        }
        match event {
            Event::Start(Tag::CodeBlock(kind)) => {
                let label = match &kind {
                    CodeBlockKind::Fenced(info) => {
                        info.split_whitespace().next().unwrap_or_default()
                    }
                    CodeBlockKind::Indented => "",
                };
                let mut code = String::new();
                for (part, _) in events.by_ref() {
                    match part {
                        Event::End(TagEnd::CodeBlock) => break,
                        Event::Text(text) => code.push_str(&text),
                        _ => (),
                    }
                }
                render_code(lines, width, &mut prefix, label, &code);
            }
            Event::Start(Tag::List(number)) => lists.push(number),
            Event::End(TagEnd::List(_)) => {
                lists.pop();
            }
            Event::Start(Tag::Item) => {
                let marker = match lists.last_mut() {
                    Some(Some(number)) => {
                        let marker = format!("{number}. ");
                        *number += 1;
                        marker
                    }
                    _ => "• ".to_owned(),
                };
                prefix.0.push(Marker::Item(marker));
            }
            Event::Start(Tag::BlockQuote(_)) => prefix.0.push(Marker::Quote),
            Event::End(TagEnd::Item | TagEnd::BlockQuote(_)) => {
                row.flush(lines, width, &mut prefix);
                prefix.0.pop();
            }
            Event::Start(tag) => {
                styles.push(style);
                style = match tag {
                    Tag::Heading { .. } | Tag::Strong => style.bold(),
                    Tag::Emphasis => style.italic(),
                    Tag::Strikethrough => style.crossed_out(),
                    Tag::Link {
                        dest_url,
                        link_type,
                        ..
                    }
                    | Tag::Image {
                        dest_url,
                        link_type,
                        ..
                    } => {
                        links.push((dest_url, link_type));
                        style.fg(Color::Cyan).underlined()
                    }
                    _ => style,
                };
            }
            Event::End(tag) => {
                style = styles.pop().unwrap();
                match tag {
                    TagEnd::Heading(_) | TagEnd::Paragraph | TagEnd::HtmlBlock => {
                        row.flush(lines, width, &mut prefix)
                    }
                    TagEnd::Link | TagEnd::Image => {
                        let (url, kind) = links.pop().unwrap();
                        if !url.is_empty()
                            && !matches!(kind, LinkType::Autolink | LinkType::Email)
                            && !row.text.ends_with(url.as_ref())
                        {
                            row.push(&format!(" ({url})"), style.fg(DIM));
                        }
                    }
                    _ => (),
                }
            }
            Event::Text(text) | Event::InlineHtml(text) => row.push(&text, style),
            Event::Html(text) => {
                for part in text.split_inclusive('\n') {
                    row.push(part.trim_end_matches('\n'), style);
                    if part.ends_with('\n') {
                        row.flush(lines, width, &mut prefix);
                    }
                }
            }
            Event::Code(text) => row.push(&text, style.fg(GOLD)),
            Event::SoftBreak | Event::HardBreak => row.flush(lines, width, &mut prefix),
            Event::TaskListMarker(done) => {
                row.push(if done { "[x] " } else { "[ ] " }, style.fg(GOLD))
            }
            Event::Rule => {
                let mut line = prefix.line(width);
                line.push_span("─".repeat(width.saturating_sub(line.width())).fg(DIM));
                lines.push(line);
            }
            _ => (),
        }
    }
    row.flush(lines, width, &mut prefix);
}

fn blank_before(source: &str) -> bool {
    source
        .trim_end_matches([' ', '\t', '\r'])
        .strip_suffix('\n')
        .is_some_and(|previous| previous.trim_end_matches([' ', '\t', '\r']).ends_with('\n'))
}

#[cfg(test)]
mod tests {
    use ratatui::style::Modifier;

    use super::*;

    fn render_text(source: &str, width: usize) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        render(&mut lines, source, width);
        lines
    }

    fn rows(source: &str, width: usize) -> Vec<String> {
        render_text(source, width)
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    #[test]
    fn combines_inline_styles_and_shows_link_destinations() {
        let lines = render_text(
            "# Hi *there*\n\n**bold** ~~old~~ `let` [docs](guide.md)",
            80,
        );
        assert_eq!(lines[0].to_string(), "Hi there");
        assert!(
            lines[0].spans[1]
                .style
                .add_modifier
                .contains(Modifier::ITALIC | Modifier::BOLD)
        );
        assert!(lines[1].spans.is_empty());
        assert_eq!(lines[2].to_string(), "bold old let docs (guide.md)");
        let spans = &lines[2].spans;
        assert!(spans[0].style.add_modifier.contains(Modifier::BOLD));
        assert!(spans[2].style.add_modifier.contains(Modifier::CROSSED_OUT));
        assert_eq!(spans[4].style.fg, Some(GOLD));
        assert!(spans[6].style.add_modifier.contains(Modifier::UNDERLINED));
    }

    #[test]
    fn nests_quotes_and_lists_with_hanging_indents() {
        assert_eq!(
            rows("> 3. first\n>    - sub\n> 4. next\n\n---", 10),
            ["│ 3. first", "│    • sub", "│ 4. next", "", "──────────"]
        );
        assert_eq!(
            rows("- **abcd**efgh\n- [x] ok", 6),
            ["• abcd", "  efgh", "• [x] ", "  ok"]
        );
    }

    #[test]
    fn highlights_before_wrapping_and_preserves_code_whitespace() {
        let lines = render_text("~~~rust info\nfn f()\n\n\t/* abc\nxyz */\n~~~", 10);
        assert_eq!(lines[0].to_string(), "rust");
        assert_eq!(lines[1].spans[1], Span::styled("fn", GOLD));
        assert_eq!(lines[2].to_string(), "│ ");
        assert!(lines[3].to_string().starts_with("│     /*"));
        assert_eq!(lines.last().unwrap().spans[1], Span::styled("xyz */", DIM));
        assert!(lines.iter().all(|line| line.width() <= 10));
    }

    #[test]
    fn narrow_reflow_keeps_graphemes_and_styles() {
        let lines = render_text("**e\u{301}界界**!", 3);
        assert_eq!(lines[0].to_string(), "e\u{301}界");
        assert_eq!(lines[1].to_string(), "界!");
        assert!(
            lines[1].spans[0]
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );
        assert!(
            !lines[1].spans[1]
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );
        assert_eq!(rows("> - a", 1), ["a"]);
        assert_eq!(rows("**hello** world", 5), ["hello", "world"]);
        assert_eq!(
            rows("```text\nhello world\n```", 7),
            ["text", "│ hello", "│  ", "│ world"]
        );
    }

    #[test]
    fn sanitizes_decoded_entities_and_unfinished_code() {
        assert_eq!(
            rows("**&#x202e;**\n```sh\necho \x1b[2J", 30),
            ["�", "sh", "│ echo �[2J"]
        );
        assert_eq!(rows("<tag>\nraw\n</tag>", 30), ["<tag>", "raw", "</tag>"]);
    }
}
