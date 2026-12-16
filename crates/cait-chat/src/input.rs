use std::{collections::VecDeque, ops::Range, sync::Arc};

use arboard::Clipboard;
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::commands;

const PASTE: &str = "\0";
const HISTORY_LIMIT: usize = 64;

#[derive(Clone)]
struct Paste {
    text: Arc<str>,
    label: String,
}

#[derive(Clone, Default)]
struct Draft {
    text: String,
    pastes: Vec<Paste>,
    literal_slashes: Vec<usize>,
    cursor: usize,
    anchor: usize,
}

impl Draft {
    fn selection(&self) -> Range<usize> {
        self.anchor.min(self.cursor)..self.anchor.max(self.cursor)
    }

    fn expanded(&self, range: Range<usize>) -> String {
        let first = self.text[..range.start].matches(PASTE).count();
        Self::expand(&self.text[range], &self.pastes[first..])
    }

    fn expand(text: &str, pastes: &[Paste]) -> String {
        let mut parts = text.split(PASTE);
        let mut result = parts.next().unwrap().to_owned();
        for (part, paste) in parts.zip(pastes) {
            result.push_str(&paste.text);
            result.push_str(part);
        }
        result
    }

    fn replace(&mut self, range: Range<usize>, value: &str, paste: Option<Paste>) {
        let first = self.text[..range.start].matches(PASTE).count();
        let removed = self.text[range.clone()].matches(PASTE).count();
        self.pastes.splice(first..first + removed, paste);
        let end = range.start + value.len();
        self.literal_slashes.retain_mut(|offset| {
            if *offset >= range.end {
                *offset = end + (*offset - range.end);
                true
            } else {
                *offset < range.start
            }
        });
        self.text.replace_range(range, value);
        self.cursor = self.boundary(end);
        self.anchor = self.cursor;
    }

    fn mark_literal(&mut self, start: usize) {
        if let Err(index) = self.literal_slashes.binary_search(&start) {
            self.literal_slashes.insert(index, start);
        }
    }

    fn boundary(&self, at: usize) -> usize {
        if at == self.text.len() || self.text.is_ascii() {
            return at;
        }
        self.text
            .grapheme_indices(true)
            .map(|(i, _)| i)
            .find(|&i| i >= at)
            .unwrap_or(self.text.len())
    }

    fn previous(&self, word: bool) -> usize {
        let before = &self.text[..self.cursor];
        if word {
            let target = before
                .unicode_word_indices()
                .next_back()
                .map_or(0, |(i, _)| i)
                .max(before.rfind(PASTE).unwrap_or(0));
            before
                .grapheme_indices(true)
                .rev()
                .find(|(i, _)| *i <= target)
                .map_or(0, |(i, _)| i)
        } else {
            before
                .grapheme_indices(true)
                .next_back()
                .map_or(0, |(i, _)| i)
        }
    }

    fn next(&self, word: bool) -> usize {
        let after = &self.text[self.cursor..];
        if !word {
            return self.cursor + after.graphemes(true).next().map_or(0, str::len);
        }
        let target = after
            .unicode_word_indices()
            .next()
            .map_or(after.len(), |(i, s)| i + s.len())
            .min(after.find(PASTE).map_or(after.len(), |i| i + PASTE.len()));
        self.boundary(self.cursor + target)
    }

    fn home(&self) -> usize {
        self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1)
    }

    fn end(&self) -> usize {
        self.cursor
            + self.text[self.cursor..]
                .find('\n')
                .unwrap_or(self.text.len() - self.cursor)
    }

    fn layout(&self, width: u16) -> impl Iterator<Item = Stop<'_>> {
        let width = width.max(1);
        let mut pastes = self.pastes.iter();
        let (mut row, mut x) = (0, 0u16);
        self.text
            .grapheme_indices(true)
            .chain(std::iter::once((self.text.len(), "")))
            .map(move |(at, grapheme)| {
                let glyph = match grapheme {
                    PASTE => {
                        let label = &pastes.next().unwrap().label;
                        &label[..label.len().min(width as usize)]
                    }
                    "\t" => &"    "[..usize::from(width.min(4))],
                    "\n" => " ",
                    "" => "",
                    g if g.width() == 0
                        || g.width() > width as usize
                        || g.contains(char::is_control) =>
                    {
                        "�"
                    }
                    g => g,
                };
                let cells = glyph.width() as u16;
                if grapheme != "\n" && cells.max(1) > width - x {
                    row += 1;
                    x = 0;
                }
                let stop = Stop {
                    at,
                    row,
                    x: x.min(width - 1),
                    glyph: if x == width { "" } else { glyph },
                    paste: grapheme == PASTE,
                };
                if grapheme == "\n" {
                    row += 1;
                    x = 0;
                } else {
                    x += cells;
                }
                stop
            })
    }

    fn position(&self, width: u16) -> Stop<'_> {
        self.layout(width).find(|s| s.at == self.cursor).unwrap()
    }

    fn hit(&self, width: u16, row: usize, x: u16) -> usize {
        self.layout(width)
            .take_while(|s| s.row <= row)
            .filter(|s| s.row == row)
            .min_by_key(|s| s.x.abs_diff(x))
            .map_or(self.text.len(), |s| s.at)
    }
}

struct Stop<'a> {
    at: usize,
    row: usize,
    x: u16,
    glyph: &'a str,
    paste: bool,
}

#[derive(Default)]
pub(crate) struct Input {
    draft: Draft,
    undo: VecDeque<Draft>,
    redo: Vec<Draft>,
    clipboard: Option<Clipboard>,
    area: Rect,
    top: usize,
    goal: Option<u16>,
    dragging: bool,
}

impl Input {
    pub(crate) fn is_empty(&self) -> bool {
        self.draft.text.is_empty()
    }

    pub(crate) fn message(&self, set: &commands::CommandSet) -> String {
        let text = set.unescape(&self.draft.text, &self.draft.literal_slashes);
        if self.draft.pastes.is_empty() {
            text
        } else {
            Draft::expand(&text, &self.draft.pastes)
        }
    }

    pub(crate) fn take(&mut self) -> String {
        let text = self.draft.expanded(0..self.draft.text.len());
        self.clear();
        text
    }

    pub(crate) fn clear(&mut self) {
        self.draft = Draft::default();
        self.undo.clear();
        self.redo.clear();
        self.top = 0;
        self.goal = None;
        self.dragging = false;
    }

    fn edit(&mut self, range: Range<usize>, text: &str, paste: Option<Paste>) {
        if range.is_empty() && text.is_empty() {
            return;
        }
        if self.undo.len() == HISTORY_LIMIT {
            self.undo.pop_front();
        }
        self.undo.push_back(self.draft.clone());
        self.redo.clear();
        self.goal = None;
        self.draft.replace(range, text, paste);
    }

    fn insert(&mut self, text: &str) {
        self.edit(self.draft.selection(), text, None);
    }

    pub(crate) fn paste(&mut self, text: String) {
        if text.is_empty() {
            return;
        }
        let range = self.draft.selection();
        let text = if text.contains('\r') {
            text.replace("\r\n", "\n").replace('\r', "\n")
        } else {
            text
        };
        let lines = text.lines().count();
        if lines < 4 && text.len() <= 1024 && !text.contains(PASTE) {
            let start = range.start;
            self.edit(range, &text, None);
            if !text.starts_with(char::is_whitespace)
                && let Some(slash) = self.draft.text[..start].rfind('/')
                && !self.draft.text[slash + 1..start].contains(char::is_whitespace)
            {
                self.draft.mark_literal(slash);
            }
            let offsets = &mut self.draft.literal_slashes;
            let first = offsets.partition_point(|&i| i < start);
            offsets.splice(
                first..first,
                text.match_indices('/').map(|(i, _)| start + i),
            );
        } else {
            let label = if lines > 1 {
                format!("[pasted {lines} lines]")
            } else {
                format!("[pasted {} chars]", text.chars().count())
            };
            let paste = Paste {
                text: text.into(),
                label,
            };
            self.edit(range, PASTE, Some(paste));
        }
    }

    pub(crate) fn slash_token(&self, set: &commands::CommandSet) -> Option<Range<usize>> {
        let draft = &self.draft;
        if !draft.selection().is_empty() {
            return None;
        }
        set.token(&draft.text, draft.cursor, &draft.literal_slashes)
    }

    pub(crate) fn slash(&self, set: &commands::CommandSet) -> Option<String> {
        let token = self.slash_token(set)?;
        Some(self.draft.text[token.start + 1..self.draft.cursor].to_owned())
    }

    pub(crate) fn dismiss_slash(&mut self, set: &commands::CommandSet) {
        if let Some(token) = self.slash_token(set) {
            self.draft.mark_literal(token.start);
        }
    }

    pub(crate) fn command(&self, set: &commands::CommandSet) -> Option<commands::Invocation> {
        let draft = &self.draft;
        let mut command = set.parse(&draft.text, &draft.literal_slashes)?;
        if command.args.contains(PASTE) {
            let expanded = draft.expanded(command.start..draft.text.len());
            command.args = expanded[1 + command.command.name.len()..]
                .trim_matches([' ', '\t'])
                .to_owned();
        }
        Some(command)
    }

    pub(crate) fn remove_command(&mut self, start: usize) {
        self.edit(start..self.draft.text.len(), "", None);
    }

    pub(crate) fn complete_command(
        &mut self,
        set: &commands::CommandSet,
        name: &str,
        takes_args: bool,
    ) {
        let text = &self.draft.text;
        let range = self.slash_token(set).unwrap_or(text.len()..text.len());
        let mut completion = String::new();
        if range.start > 0 && !text[..range.start].ends_with(char::is_whitespace) {
            completion.push(' ');
        }
        completion.push('/');
        completion.push_str(name);
        let reuse_space = takes_args && text[range.end..].starts_with(char::is_whitespace);
        if takes_args && !reuse_space {
            completion.push(' ');
        }
        self.edit(range, &completion, None);
        if reuse_space {
            self.move_to(self.draft.next(false), false);
        }
    }

    fn move_to(&mut self, at: usize, extend: bool) {
        self.draft.cursor = at;
        if !extend {
            self.draft.anchor = at;
        }
        self.goal = None;
    }

    fn vertical(&mut self, down: bool, extend: bool) {
        let width = if self.area.width == 0 {
            u16::MAX
        } else {
            self.area.width
        };
        let pos = self.draft.position(width);
        let x = self.goal.unwrap_or(pos.x);
        let row = if down {
            pos.row + 1
        } else {
            pos.row.saturating_sub(1)
        };
        let at = self.draft.hit(width, row, x);
        self.move_to(at, extend);
        self.goal = Some(x);
    }

    fn clipboard(&mut self) -> Option<&mut Clipboard> {
        if self.clipboard.is_none() {
            self.clipboard = Clipboard::new().ok();
        }
        self.clipboard.as_mut()
    }

    pub(crate) fn key(&mut self, key: KeyEvent) -> bool {
        use KeyCode::*;
        if key.kind == KeyEventKind::Release {
            return false;
        }
        self.dragging = false;
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let ctrl = key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::SUPER);
        let word = ctrl || key.modifiers.contains(KeyModifiers::ALT);
        let selection = self.draft.selection();
        let selected = !selection.is_empty();
        match key.code {
            Enter if shift || word => self.insert("\n"),
            Char('j') if ctrl => self.insert("\n"),
            Char('a' | 'A') if ctrl => {
                self.draft.anchor = 0;
                self.move_to(self.draft.text.len(), true);
            }
            Char('c' | 'C' | 'x' | 'X') if ctrl && selected => {
                let text = self.draft.expanded(selection);
                if self.clipboard().is_some_and(|c| c.set_text(text).is_ok())
                    && matches!(key.code, Char('x' | 'X'))
                {
                    self.insert("");
                }
            }
            Char('v' | 'V') if ctrl => {
                if let Some(text) = self.clipboard().and_then(|c| c.get_text().ok()) {
                    self.paste(text);
                }
            }
            Char('z') if ctrl && !shift => {
                if let Some(previous) = self.undo.pop_back() {
                    self.redo.push(std::mem::replace(&mut self.draft, previous));
                    self.goal = None;
                }
            }
            Char('z' | 'Z' | 'y') if ctrl => {
                if let Some(next) = self.redo.pop() {
                    self.undo
                        .push_back(std::mem::replace(&mut self.draft, next));
                    self.goal = None;
                }
            }
            Char('w' | 'u') if ctrl => {
                let start = if key.code == Char('u') {
                    self.draft.home()
                } else {
                    self.draft.previous(true)
                };
                self.edit(
                    if selected {
                        selection
                    } else {
                        start..self.draft.cursor
                    },
                    "",
                    None,
                );
            }
            Char('e') if ctrl => self.move_to(self.draft.end(), shift),
            Char(c) if !word && !c.is_control() => self.insert(c.encode_utf8(&mut [0; 4])),
            Left | Right if selected && !shift && !word => {
                self.move_to(
                    if key.code == Left {
                        selection.start
                    } else {
                        selection.end
                    },
                    false,
                );
            }
            Left => self.move_to(self.draft.previous(word), shift),
            Right => self.move_to(self.draft.next(word), shift),
            Up | Down => self.vertical(key.code == Down, shift),
            Home => self.move_to(if ctrl { 0 } else { self.draft.home() }, shift),
            End => self.move_to(
                if ctrl {
                    self.draft.text.len()
                } else {
                    self.draft.end()
                },
                shift,
            ),
            Backspace | Delete if selected => self.insert(""),
            Backspace => self.edit(self.draft.previous(word)..self.draft.cursor, "", None),
            Delete => self.edit(self.draft.cursor..self.draft.next(word), "", None),
            Esc if selected => self.move_to(self.draft.cursor, false),
            _ => return false,
        }
        true
    }

    pub(crate) fn mouse(&mut self, mouse: MouseEvent) -> bool {
        use MouseEventKind::*;
        let area = self.area;
        if area.is_empty() {
            return false;
        }
        let extend = match mouse.kind {
            Down(MouseButton::Left) if area.contains((mouse.column, mouse.row).into()) => {
                self.dragging = true;
                mouse.modifiers.contains(KeyModifiers::SHIFT)
            }
            Drag(MouseButton::Left) if self.dragging => true,
            Up(MouseButton::Left) if self.dragging => {
                self.dragging = false;
                true
            }
            _ => return false,
        };
        let row = (self.top + mouse.row as usize).saturating_sub(area.y as usize);
        let at = self
            .draft
            .hit(area.width, row, mouse.column.saturating_sub(area.x));
        self.move_to(at, extend);
        true
    }

    pub(crate) fn height(&self, width: u16) -> u16 {
        let rows = self.draft.layout(width).last().unwrap().row + 1;
        u16::try_from(rows).unwrap_or(u16::MAX)
    }

    pub(crate) fn render(&mut self, frame: &mut Frame, area: Rect, focused: bool) {
        let area = area.intersection(frame.area());
        if self.area.width != area.width {
            self.goal = None;
        }
        self.area = area;
        if area.is_empty() {
            return;
        }
        let mut layout = self.draft.layout(area.width);
        let cursor = layout.find(|s| s.at == self.draft.cursor).unwrap();
        let height = area.height as usize;
        let last_row = layout.last().map_or(cursor.row, |s| s.row);
        self.top = self
            .top
            .min((last_row + 1).saturating_sub(height))
            .clamp((cursor.row + 1).saturating_sub(height), cursor.row);
        let selection = self.draft.selection();
        for stop in self
            .draft
            .layout(area.width)
            .skip_while(|s| s.row < self.top)
            .take_while(|s| s.row < self.top + height)
        {
            let mut style = Style::default();
            if stop.paste {
                style = style.add_modifier(Modifier::ITALIC | Modifier::BOLD);
            }
            if selection.contains(&stop.at) {
                style = style.add_modifier(Modifier::REVERSED);
            }
            let y = area.y + (stop.row - self.top) as u16;
            frame
                .buffer_mut()
                .set_string(area.x + stop.x, y, stop.glyph, style);
        }
        if focused {
            frame.set_cursor_position((area.x + cursor.x, area.y + (cursor.row - self.top) as u16));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands;
    use crossterm::event::KeyCode::{Backspace, Char, Delete, Enter, Home, Left, Right, Tab, Up};
    use ratatui::{Terminal, backend::TestBackend};

    fn chat() -> &'static commands::CommandSet {
        &commands::chat::COMMANDS
    }

    const SHIFT: KeyModifiers = KeyModifiers::SHIFT;
    const CTRL: KeyModifiers = KeyModifiers::CONTROL;
    const NONE: KeyModifiers = KeyModifiers::NONE;

    fn press(input: &mut Input, code: KeyCode, modifiers: KeyModifiers) {
        assert!(input.key(KeyEvent::new(code, modifiers)));
    }

    fn render(input: &mut Input, area: Rect) -> Terminal<TestBackend> {
        let mut terminal = Terminal::new(TestBackend::new(36, 8)).unwrap();
        terminal
            .draw(|frame| input.render(frame, area, true))
            .unwrap();
        terminal
    }

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: NONE,
        }
    }

    #[test]
    fn four_line_paste_renders_as_one_label_and_expands_on_submit() {
        for text in ["one\ntwo\nthree\nfour", "one\ntwo\nthree\nfour\n"] {
            let mut input = Input::default();
            input.paste(text.into());
            assert_eq!(input.height(30), 1);
            let mut terminal = render(&mut input, Rect::new(2, 1, 30, 2));
            let label = "[pasted 4 lines]";
            let row = terminal.backend().buffer();
            let shown: String = (2..2 + label.len() as u16)
                .map(|x| row[(x, 1)].symbol())
                .collect();
            assert_eq!(shown, label);
            assert_eq!(
                terminal.get_cursor_position().unwrap(),
                (2 + label.len() as u16, 1).into()
            );
            assert_eq!(input.take(), text);
            assert!(input.is_empty());
            press(&mut input, Char('z'), CTRL);
            assert!(input.is_empty());
        }
    }

    #[test]
    fn short_pastes_remain_editable_and_newlines_do_not_submit() {
        let mut input = Input::default();
        input.paste("one\r\ntwo".into());
        assert_eq!(input.height(30), 2);
        press(&mut input, Backspace, NONE);
        for (key, modifiers) in [
            (Enter, SHIFT),
            (Enter, KeyModifiers::ALT),
            (Char('j'), CTRL),
        ] {
            press(&mut input, key, modifiers);
        }
        assert!(!input.key(KeyEvent::new(Enter, NONE)));
        assert!(!input.key(KeyEvent::new(Tab, NONE)));
        assert!(!input.key(KeyEvent::new(Char('c'), CTRL)));
        assert!(!input.key(KeyEvent::new_with_kind(
            Char('x'),
            NONE,
            KeyEventKind::Release
        )));
        assert_eq!(input.take(), "one\ntw\n\n\n");
    }

    #[test]
    fn collapsed_pastes_are_atomic_even_next_to_literal_labels() {
        let mut input = Input::default();
        let first = "x".repeat(5000);
        let second = "a\nb\nc\nd";
        input.paste("[pasted 4 lines] ".into());
        input.paste(second.into());
        press(&mut input, Left, NONE);
        input.paste(first.clone());
        press(&mut input, Right, SHIFT);
        assert_eq!(input.draft.expanded(input.draft.selection()), second);
        press(&mut input, Delete, NONE);
        press(&mut input, Backspace, NONE);
        assert_eq!(input.draft.text, "[pasted 4 lines] ");
        press(&mut input, Char('z'), CTRL);
        press(&mut input, Char('z'), CTRL);
        press(&mut input, Char('z'), CTRL | SHIFT);
        assert_eq!(input.take(), format!("[pasted 4 lines] {first}"));
    }

    #[test]
    fn slash_completion_replaces_the_final_token_even_with_the_cursor_inside() {
        let mut input = Input::default();
        input.insert("前\nsee /model ");
        input.move_to("前\nsee /".len(), false);
        assert_eq!(input.slash(chat()).as_deref(), Some(""));
        press(&mut input, Right, NONE);
        assert_eq!(input.slash(chat()).as_deref(), Some("m"));
        input.complete_command(chat(), "title", true);
        input.insert("new");
        assert_eq!(input.take(), "前\nsee /title new");
    }

    #[test]
    fn palette_completion_appends_at_the_end_without_replacing_a_selection() {
        let mut input = Input::default();
        input.insert("draft");
        press(&mut input, Home, SHIFT);
        input.complete_command(chat(), "title", true);
        assert_eq!(input.message(chat()), "draft /title ");
        press(&mut input, Char('z'), CTRL);
        input.insert("draft ");
        input.complete_command(chat(), "quit", false);
        assert_eq!(input.message(chat()), "draft /quit");
        assert_eq!(input.command(chat()).unwrap().command.name, "quit");
    }

    #[test]
    fn selection_blocks_autocomplete_but_not_submission() {
        let mut input = Input::default();
        input.insert("/quit");
        press(&mut input, Left, SHIFT);
        assert_eq!(input.slash(chat()), None);
        assert_eq!(input.command(chat()).unwrap().command.name, "quit");
        input.dismiss_slash(chat());
        press(&mut input, Right, NONE);
        assert_eq!(input.slash(chat()).as_deref(), Some("quit"));
        assert!(input.command(chat()).is_some());
    }

    #[test]
    fn pasted_and_dismissed_slashes_follow_edits_and_history() {
        let mut input = Input::default();
        input.insert("/qui");
        input.dismiss_slash(chat());
        input.insert("t");
        assert!(input.command(chat()).is_none());
        press(&mut input, Home, NONE);
        input.paste("前 /quit\r\n".into());
        assert_eq!(
            input.draft.literal_slashes,
            ["前 ".len(), "前 /quit\n".len()]
        );
        press(&mut input, KeyCode::End, NONE);
        assert_eq!(input.slash(chat()), None);
        assert!(input.command(chat()).is_none());
        press(&mut input, Home, NONE);
        press(&mut input, Right, SHIFT);
        input.insert("/");
        assert_eq!(input.command(chat()).unwrap().start, "前 /quit\n".len());
        press(&mut input, Char('z'), CTRL);
        press(&mut input, Left, NONE);
        assert!(input.command(chat()).is_none());
        press(&mut input, Char('y'), CTRL);
        assert!(input.command(chat()).is_some());
        press(&mut input, KeyCode::End, NONE);
        press(&mut input, Char('u'), CTRL);
        press(&mut input, Backspace, NONE);
        assert_eq!(input.message(chat()), "前 /quit");
        assert!(input.command(chat()).is_none());
    }

    #[test]
    fn pasted_command_names_are_literal_but_pasted_arguments_are_allowed() {
        for (typed, pasted) in [("", "/quit"), ("/", "quit"), ("/ti", "tle unsafe")] {
            let mut input = Input::default();
            input.insert(typed);
            input.paste(pasted.into());
            assert_eq!(input.slash(chat()), None);
            assert!(input.command(chat()).is_none());
            assert_eq!(input.message(chat()), format!("{typed}{pasted}"));
        }
        let mut input = Input::default();
        input.insert("/title");
        input.paste(" hello".into());
        assert_eq!(input.command(chat()).unwrap().args, "hello");
    }

    #[test]
    fn message_unescapes_typed_commands_outside_code_before_expanding_pastes() {
        let mut input = Input::default();
        input.insert(r"\/quit ` \/quit ` ");
        input.paste(r"\/quit ".into());
        input.paste("\0 \\/quit".into());
        input.insert(r" \/new ");
        input.paste("a\nb\nc\nd".into());
        assert_eq!(
            input.message(chat()),
            "/quit ` \\/quit ` \\/quit \0 \\/quit /new a\nb\nc\nd"
        );
        assert!(input.take().starts_with(r"\/quit"));
    }

    #[test]
    fn command_expands_only_its_arguments_and_removal_is_undoable() {
        let mut input = Input::default();
        let prefix = "\0/quit";
        let lines = "a\nb\nc\nd";
        input.paste(prefix.into());
        input.insert("  /title  first ");
        input.paste(lines.into());
        input.insert(" last");
        let command = input.command(chat()).unwrap();
        assert_eq!(command.args, format!("first {lines} last"));
        input.remove_command(command.start);
        assert_eq!(input.message(chat()), format!("{prefix}  "));
        press(&mut input, Char('z'), CTRL);
        assert_eq!(input.command(chat()).unwrap().args, command.args);
        assert_eq!(
            input.message(chat()),
            format!("{prefix}  /title  first {lines} last")
        );
    }

    #[test]
    fn grapheme_editing_and_selection_cross_line_boundaries() {
        let mut input = Input::default();
        input.paste("e\u{301}界\nbody".into());
        press(&mut input, Home, NONE);
        press(&mut input, Left, SHIFT);
        press(&mut input, Left, SHIFT);
        assert_eq!(input.draft.expanded(input.draft.selection()), "界\n");
        press(&mut input, Char('!'), NONE);
        press(&mut input, Left, NONE);
        press(&mut input, Backspace, NONE);
        assert_eq!(input.take(), "!body");
    }

    #[test]
    fn wrap_scroll_and_vertical_motion_share_cell_coordinates() {
        let mut input = Input::default();
        input.paste("a界bcd\nx\na界b".into());
        assert_eq!(input.height(5), 4);
        let mut terminal = render(&mut input, Rect::new(2, 1, 5, 2));
        assert_eq!(terminal.get_cursor_position().unwrap(), (6, 2).into());
        assert_eq!(input.top, 2);
        press(&mut input, Up, NONE);
        assert!(input.draft.text[..input.draft.cursor].ends_with('x'));
        press(&mut input, Up, NONE);
        press(&mut input, Up, NONE);
        assert_eq!(&input.draft.text[..input.draft.cursor], "a界b");
        render(&mut input, Rect::new(2, 1, 5, 2));
        assert_eq!(input.top, 0);
        render(&mut input, Rect::new(0, 0, 1, 1));
        render(&mut input, Rect::default());
        assert_eq!(input.take(), "a界bcd\nx\na界b");
    }

    #[test]
    fn mouse_drag_selects_wrapped_graphemes_at_scrolled_offset() {
        use MouseEventKind::*;
        let mut input = Input::default();
        input.paste("start\na界bcd".into());
        render(&mut input, Rect::new(3, 2, 4, 2));
        let left = MouseButton::Left;
        assert!(!input.mouse(mouse(Down(left), 1, 1)));
        assert!(input.mouse(mouse(Down(left), 4, 2)));
        assert!(input.mouse(mouse(Drag(left), 4, 3)));
        assert!(input.mouse(mouse(Up(left), 4, 3)));
        assert!(!input.mouse(mouse(Drag(left), 4, 2)));
        assert_eq!(input.draft.expanded(input.draft.selection()), "界bc");
        let screen = render(&mut input, Rect::new(3, 2, 4, 2));
        let cells = screen.backend().buffer();
        assert!(cells[(4, 2)].modifier.contains(Modifier::REVERSED));
        assert!(!cells[(4, 3)].modifier.contains(Modifier::REVERSED));
        input.paste("-".into());
        assert_eq!(input.take(), "start\na-d");
    }
}
