use std::collections::{HashMap, HashSet};

use cait_client::{
    CompactionId, CompactionOutcome, CompactionRecord, HistoryItem, ServerExtension, ServerHistory,
    ServerItem, StatusId, StatusRecord, StatusReport,
};
use cait_core::{Message, Part, Role, ToolResult, ToolStatus, Usage};
use ratatui::{
    style::{Color, Stylize},
    text::{Line, Span},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::{
    markdown,
    view::{DIM, GOLD, GREEN, INK, RED},
};

pub fn clean(text: &str) -> String {
    text.chars().map(clean_char).collect()
}

pub fn clean_char(ch: char) -> char {
    match ch {
        '\n' | '\r' | '\t' => ' ',
        '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200e}' | '\u{200f}' => '�',
        ch if ch.is_control() => '�',
        ch => ch,
    }
}

pub fn clip(text: &str, width: usize) -> String {
    let text = clean(text);
    if text.width() <= width {
        return text;
    }
    let mut left = width;
    let mut out = String::new();
    for g in text.graphemes(true) {
        if g.width() >= left {
            break;
        }
        out.push_str(g);
        left -= g.width();
    }
    if width > 0 {
        out.push('…');
    }
    out
}

pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = vec![];
    for raw in text.split('\n') {
        let text = clean(&raw.replace('\t', "    "));
        wrap_line(&text, width, |row| lines.push(row.to_owned()));
    }
    lines
}

pub fn wrap_line(text: &str, width: usize, mut emit: impl FnMut(&str)) {
    let width = width.max(1);
    let mut start = 0;
    let mut used = 0;
    let mut append = |offset, len| {
        if used > 0 && used + len > width {
            emit(&text[start..offset]);
            start = offset;
            used = 0;
        }
        used += len;
    };
    for (offset, word) in text.split_word_bound_indices() {
        let len = word.width();
        if len <= width {
            append(offset, len);
        } else {
            for (index, grapheme) in word.grapheme_indices(true) {
                append(offset + index, grapheme.width());
            }
        }
    }
    emit(&text[start..]);
}

enum Entry {
    Speaker(&'static str),
    Text(Role, String),
    MessageEnd,
    Reasoning(ReasoningRow),
    Tool(ToolRow),
    Compaction(CompactionRow),
    Status(StatusRow),
}

#[derive(Default)]
struct ReasoningRow {
    text: String,
    requested: bool,
    expanded: bool,
    done: bool,
    top: usize,
    max_top: usize,
}

impl ReasoningRow {
    fn render(&mut self, lines: &mut Vec<Line<'static>>, width: usize, height: usize) {
        let text = self.text.trim_matches(['\r', '\n']);
        let readable = !text.trim().is_empty();
        if !readable && !self.done && !self.requested {
            return;
        }
        let (symbol, color) = if self.done {
            ("✓", GREEN)
        } else {
            ("…", DIM)
        };
        let mut header = Line::from(vec![symbol.fg(color), " computing".fg(DIM)]);
        if readable {
            header.push_span(if self.expanded { " ▾" } else { " ▸" }.fg(DIM));
        }
        if !readable || !self.expanded {
            lines.push(header);
            return;
        }
        let rows = wrap(text, width.saturating_sub(4));
        self.max_top = rows.len().saturating_sub(height);
        self.top = self.top.min(self.max_top);
        if self.max_top > 0 {
            header.push_span(format!(
                " · {}–{}/{}",
                self.top + 1,
                self.top + height,
                rows.len()
            ));
        }
        lines.push(header);
        for row in rows.into_iter().skip(self.top).take(height) {
            lines.push(Line::from(vec!["  │ ".fg(DIM), row.fg(DIM)]));
        }
    }
}

struct ToolRow {
    name: String,
    arguments: Option<serde_json::Value>,
    result: Option<Box<ToolResult>>,
    expanded: bool,
    reviewing: bool,
}

impl ToolRow {
    fn render(&self, lines: &mut Vec<Line<'static>>, width: usize) {
        let (symbol, color) = self.state();
        let preview = self.preview();
        lines.push(status_header(
            symbol,
            color,
            &self.name,
            preview.as_deref(),
            width,
        ));
        if !self.expanded {
            return;
        }
        if let Some(arguments) = &self.arguments {
            let text = match arguments {
                serde_json::Value::String(raw) => raw.clone(),
                _ => format!("{arguments:#}"),
            };
            tool_detail(lines, &text, width, DIM);
        }
        if let Some(result) = &self.result {
            let text = result.text().trim_matches(['\r', '\n']);
            if !text.is_empty() {
                tool_detail(lines, text, width, if color == RED { RED } else { INK });
            }
        }
    }

    fn state(&self) -> (&'static str, Color) {
        if let Some(result) = self.result.as_deref() {
            match result.status {
                ToolStatus::Ok if result.output.exit_code.is_none_or(|code| code == 0) => {
                    ("✓", GREEN)
                }
                _ => ("✗", RED),
            }
        } else if self.reviewing {
            ("?", GOLD)
        } else {
            ("…", DIM)
        }
    }

    /// A one-line hint of what the call is about: the file, command, or other
    /// target from its arguments, falling back to what a result says it wrote
    /// when a replayed transcript has no matching call.
    fn preview(&self) -> Option<String> {
        if let Some(arguments) = &self.arguments
            && let Some(preview) = argument_preview(&self.name, arguments)
        {
            return Some(preview);
        }
        let result = self.result.as_deref()?;
        if let Some(path) = result.output.written.first() {
            return one_line(&path.display().to_string());
        }
        result.output.annotation.as_deref().and_then(one_line)
    }
}

fn status_header(
    symbol: &str,
    color: Color,
    name: &str,
    preview: Option<&str>,
    width: usize,
) -> Line<'static> {
    // Keep the status symbol visible at any width: spend what is left after
    // the symbol on the name, then on as much preview as fits.
    let available = width.saturating_sub(symbol.width() + 1);
    let name = clip(name, available);
    let name_width = name.width();
    let room = available.saturating_sub(name_width + 3);
    let preview = preview.filter(|_| room >= 4);
    let mut spans = vec![
        symbol.to_owned().fg(color),
        " ".fg(DIM),
        name.fg(GOLD).bold(),
    ];
    if let Some(preview) = preview {
        spans.push(" • ".fg(DIM));
        spans.push(clip(preview, room).fg(DIM));
    }
    Line::from(spans)
}

struct CompactionRow {
    id: CompactionId,
    automatic: bool,
    instructions: Option<String>,
    outcome: Option<CompactionOutcome>,
    expanded: bool,
}

impl CompactionRow {
    fn render(&self, lines: &mut Vec<Line<'static>>, width: usize) {
        let (symbol, color) = match &self.outcome {
            None => ("…", DIM),
            Some(CompactionOutcome::Completed { .. }) => ("✓", GREEN),
            Some(CompactionOutcome::Failed { .. } | CompactionOutcome::Cancelled) => ("✗", RED),
        };
        let preview = match &self.outcome {
            Some(CompactionOutcome::Completed {
                covered_messages,
                estimated_tokens,
                ..
            }) => {
                let covered = match covered_messages {
                    1 => "1 message".to_owned(),
                    n => format!("{n} messages"),
                };
                let mut text = format!("{covered} · ~{estimated_tokens} tokens");
                if self.automatic {
                    text.push_str(" · automatic");
                }
                Some(text)
            }
            Some(CompactionOutcome::Failed { error }) => one_line(error),
            Some(CompactionOutcome::Cancelled) => Some("cancelled".into()),
            None => self
                .instructions
                .as_deref()
                .and_then(one_line)
                .or_else(|| self.automatic.then(|| "automatic".into())),
        };
        lines.push(status_header(
            symbol,
            color,
            "compact",
            preview.as_deref(),
            width,
        ));
        if !self.expanded {
            return;
        }
        if let Some(instructions) = &self.instructions {
            tool_detail(lines, instructions, width, DIM);
        }
        match &self.outcome {
            Some(CompactionOutcome::Failed { error }) => tool_detail(lines, error, width, RED),
            Some(CompactionOutcome::Cancelled) => tool_detail(lines, "cancelled", width, RED),
            _ => {}
        }
    }
}

enum StatusState {
    Pending,
    Report(StatusReport),
    Failed(String),
}

struct StatusRow {
    id: StatusId,
    state: StatusState,
}

impl StatusRow {
    fn render(&self, lines: &mut Vec<Line<'static>>, width: usize) {
        match &self.state {
            StatusState::Pending => {
                lines.push(status_header("…", DIM, "status", None, width));
            }
            StatusState::Report(report) => render_status(lines, report, width),
            StatusState::Failed(error) => {
                let error = one_line(error);
                lines.push(status_header("✗", RED, "status", error.as_deref(), width));
            }
        }
    }
}

fn argument_preview(name: &str, arguments: &serde_json::Value) -> Option<String> {
    // Providers may hand arguments over as raw JSON text, possibly cut short.
    let parsed;
    let arguments = match arguments {
        serde_json::Value::String(raw) => match serde_json::from_str::<serde_json::Value>(raw) {
            Ok(value) => {
                parsed = value;
                &parsed
            }
            Err(_) => return one_line(raw),
        },
        arguments => arguments,
    };
    let field = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| arguments.get(key).and_then(serde_json::Value::as_str))
            .and_then(one_line)
    };
    match name {
        "read" | "write" | "edit" | "view_image" => field(&["path", "file_path"]),
        "bash" => field(&["command"]),
        _ => field(&[
            "path",
            "file_path",
            "file",
            "command",
            "cmd",
            "dir",
            "directory",
            "pattern",
            "query",
            "url",
            "name",
        ])
        .or_else(|| {
            // Unknown tools still get a preview when their arguments are small
            // enough to read as one blob, but never the empty `{}` placeholder.
            match arguments {
                serde_json::Value::Null => None,
                serde_json::Value::Object(map) if map.is_empty() => None,
                serde_json::Value::Array(items) if items.is_empty() => None,
                _ => serde_json::to_string(arguments)
                    .ok()
                    .and_then(|text| one_line(&text)),
            }
        }),
    }
}

fn one_line(text: &str) -> Option<String> {
    let text = clean(text).split_whitespace().collect::<Vec<_>>().join(" ");
    (!text.is_empty()).then_some(text)
}

fn tool_detail(lines: &mut Vec<Line<'static>>, text: &str, width: usize, color: Color) {
    for line in wrap(text, width.saturating_sub(4)) {
        lines.push(Line::from(vec!["  │ ".fg(DIM), line.fg(color)]));
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Context {
    #[default]
    Unknown,
    Reported(Usage),
    Compacted(Option<u32>),
}

#[derive(Default)]
pub struct Transcript {
    history: Vec<Entry>,
    pending: HashMap<String, usize>,
    reviewing: HashSet<String>,
    pub streaming: String,
    live_reasoning: Option<usize>,
    lines: Vec<Line<'static>>,
    width: usize,
    reasoning_height: usize,
    offsets: Vec<usize>,
    reveal: Option<usize>,
    pub context: Context,
    messages: usize,
    covered_messages: usize,
    pub top: Option<usize>,
    pub max_top: usize,
}

impl Transcript {
    pub fn reset(&mut self, history: ServerHistory) {
        *self = Self::default();
        for item in history.items {
            self.apply_item(item);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.history.is_empty() && self.streaming.is_empty()
    }

    pub fn can_compact(&self) -> bool {
        self.messages > self.covered_messages
    }

    pub fn compacted(&mut self, covered_messages: usize, estimated_tokens: Option<u32>) {
        self.covered_messages = covered_messages;
        self.context = Context::Compacted(estimated_tokens);
    }

    fn invalidate(&mut self, index: usize) {
        if let Some(&start) = self.offsets.get(index) {
            self.lines.truncate(start);
            self.offsets.truncate(index);
        }
    }

    pub fn toggle(&mut self, index: usize) {
        let expanded = match self.history.get_mut(index) {
            Some(Entry::Tool(tool)) => &mut tool.expanded,
            Some(Entry::Reasoning(row)) => &mut row.expanded,
            Some(Entry::Compaction(row)) => &mut row.expanded,
            _ => return,
        };
        *expanded = !*expanded;
        self.reveal = Some(index);
        self.invalidate(index);
    }

    pub fn scroll_reasoning(&mut self, index: usize, amount: isize) -> bool {
        let Some(Entry::Reasoning(row)) = self.history.get_mut(index) else {
            return false;
        };
        let next = row.top.saturating_add_signed(amount).min(row.max_top);
        if !row.expanded || next == row.top {
            return false;
        }
        row.top = next;
        self.invalidate(index);
        true
    }

    pub fn visible_toggles(&self, height: usize) -> impl Iterator<Item = (usize, usize)> + '_ {
        let top = self.top.unwrap_or(self.max_top);
        let first = self
            .offsets
            .partition_point(|&start| start <= top)
            .saturating_sub(1);
        self.offsets
            .iter()
            .enumerate()
            .skip(first)
            .take_while(move |&(_, &start)| start < top + height)
            .filter(|&(index, _)| match &self.history[index] {
                Entry::Reasoning(row) => !row.text.trim().is_empty(),
                Entry::Tool(_) | Entry::Compaction(_) => true,
                _ => false,
            })
            .flat_map(move |(index, &start)| {
                let end = self
                    .offsets
                    .get(index + 1)
                    .copied()
                    .unwrap_or(self.lines.len());
                (start.max(top)..end.min(top + height)).map(move |line| (line - top, index))
            })
    }

    pub fn begin_reasoning(&mut self) {
        let index = self.reasoning_index();
        if let Entry::Reasoning(row) = &mut self.history[index] {
            row.requested = true;
            self.invalidate(index);
        }
    }

    fn reasoning_index(&mut self) -> usize {
        *self.live_reasoning.get_or_insert_with(|| {
            self.history.push(Entry::Reasoning(ReasoningRow::default()));
            self.history.len() - 1
        })
    }

    pub fn push_reasoning(&mut self, text: &str) {
        let index = self.reasoning_index();
        if let Entry::Reasoning(row) = &mut self.history[index] {
            let redraw = row.expanded || row.text.trim().is_empty();
            row.text.push_str(text);
            if redraw {
                self.invalidate(index);
            }
        }
    }

    fn take_reasoning(&mut self) -> Option<ReasoningRow> {
        let index = self.live_reasoning.take()?;
        self.invalidate(index);
        if self.reveal == Some(index) {
            self.reveal = None;
        }
        match self.history.remove(index) {
            Entry::Reasoning(row) => Some(row),
            _ => unreachable!(),
        }
    }

    pub fn clear_stream(&mut self) {
        self.streaming.clear();
        self.take_reasoning();
    }

    pub fn commit(&mut self, message: Message) {
        self.messages += 1;
        self.streaming.clear();
        let mut live = self.take_reasoning();
        if let Some(usage) = message.usage {
            self.context = Context::Reported(usage);
        }
        if message.role == Role::Assistant
            && !message
                .parts
                .iter()
                .any(|part| matches!(part, Part::Reasoning { text } if !text.trim().is_empty()))
        {
            // Some streams supply a summary only in deltas, not the final message.
            let mut row = live.take().unwrap_or_default();
            let used_reasoning = message
                .usage
                .and_then(|usage| usage.reasoning_tokens)
                .is_some_and(|n| n > 0);
            if !row.text.trim().is_empty() || used_reasoning {
                row.done = true;
                self.history.push(Entry::Reasoning(row));
            }
        }
        let speaker = match message.role {
            Role::User => Some("You"),
            Role::Assistant => Some("Cait"),
            _ => None,
        };
        let mut in_message = false;
        for part in message.parts {
            if in_message && matches!(part, Part::ToolCall(_) | Part::ToolResult(_)) {
                self.history.push(Entry::MessageEnd);
                in_message = false;
            }
            match part {
                Part::Text { text } => {
                    let body = text.trim_matches(['\r', '\n']);
                    if body.is_empty() {
                        continue;
                    }
                    if !in_message && let Some(label) = speaker {
                        self.history.push(Entry::Speaker(label));
                        in_message = true;
                    }
                    self.history
                        .push(Entry::Text(message.role, body.to_owned()));
                }
                Part::Reasoning { text } => {
                    if !text.trim().is_empty() {
                        self.history.push(Entry::Reasoning(ReasoningRow {
                            text,
                            done: true,
                            ..live.take().unwrap_or_default()
                        }));
                    }
                }
                Part::Signature { .. } => (),
                Part::Image(image) => {
                    if !in_message && let Some(label) = speaker {
                        self.history.push(Entry::Speaker(label));
                        in_message = true;
                    }
                    self.history.push(Entry::Text(
                        Role::System,
                        format!("Image · {}", image.media_type),
                    ));
                }
                Part::ToolCall(call) => {
                    let reviewing = self.reviewing.contains(&call.id);
                    self.pending.insert(call.id, self.history.len());
                    self.history.push(Entry::Tool(ToolRow {
                        name: call.name,
                        arguments: Some(call.arguments),
                        result: None,
                        expanded: false,
                        reviewing,
                    }));
                }
                Part::ToolResult(result) => {
                    if let Some(index) = self.pending.remove(&result.id) {
                        self.set_result(index, result);
                    } else {
                        self.history.push(Entry::Tool(ToolRow {
                            name: result.tool.clone(),
                            arguments: None,
                            result: Some(Box::new(result)),
                            expanded: false,
                            reviewing: false,
                        }));
                    }
                }
            }
        }
        if in_message {
            self.history.push(Entry::MessageEnd);
        }
    }

    pub fn finish_tool(&mut self, result: ToolResult) {
        if let Some(&index) = self.pending.get(&result.id) {
            self.set_result(index, result);
        } else {
            self.reviewing.remove(&result.id);
        }
    }

    /// The automatic reviewer has started looking at this tool call.
    pub fn review_started(&mut self, call_id: &str) {
        self.reviewing.insert(call_id.to_owned());
        self.set_reviewing(call_id, true);
    }

    /// The reviewer finished, failed, or the call otherwise left review.
    pub fn review_finished(&mut self, call_id: &str) {
        self.reviewing.remove(call_id);
        self.set_reviewing(call_id, false);
    }

    fn set_reviewing(&mut self, call_id: &str, reviewing: bool) {
        let Some(&index) = self.pending.get(call_id) else {
            return;
        };
        let changed = if let Some(Entry::Tool(tool)) = self.history.get_mut(index) {
            let changed = tool.reviewing != reviewing;
            tool.reviewing = reviewing;
            changed
        } else {
            false
        };
        if changed {
            self.invalidate(index);
        }
    }

    fn set_result(&mut self, index: usize, result: ToolResult) {
        self.reviewing.remove(&result.id);
        if let Entry::Tool(tool) = &mut self.history[index] {
            if tool.expanded
                && tool.result.is_none()
                && self.top.is_none()
                && self
                    .offsets
                    .get(index)
                    .is_some_and(|line| *line >= self.max_top)
            {
                self.reveal = Some(index);
            }
            tool.result = Some(Box::new(result));
            tool.reviewing = false;
            self.invalidate(index);
        }
    }

    /// Append a journal entry, the server's record of something that happened
    /// to the thread rather than something said in it. New entries bring the
    /// view back to the tail, since they are the answer to what the user just
    /// did.
    pub fn apply_item(&mut self, item: ServerItem) {
        match item {
            HistoryItem::Message(message) => self.commit(message),
            HistoryItem::Compaction(record) => self.apply_compaction(record),
            HistoryItem::Configured(_) => (),
            HistoryItem::Custom(ServerExtension::Status(record)) => self.apply_status(record),
        }
    }

    /// Fold a compaction start/end pair into one tool-like row.
    pub fn apply_compaction(&mut self, record: CompactionRecord) {
        match record {
            CompactionRecord::Started {
                id,
                automatic,
                instructions,
            } => {
                if let Some(index) = self.compaction_index(id) {
                    if let Entry::Compaction(row) = &mut self.history[index] {
                        row.automatic = automatic;
                        row.instructions = instructions;
                    }
                    self.invalidate(index);
                } else {
                    self.history.push(Entry::Compaction(CompactionRow {
                        id,
                        automatic,
                        instructions,
                        outcome: None,
                        expanded: false,
                    }));
                    self.top = None;
                }
            }
            CompactionRecord::Ended { id, outcome } => {
                if let Some(index) = self.compaction_index(id) {
                    if let Entry::Compaction(row) = &mut self.history[index] {
                        row.outcome = Some(outcome);
                    }
                    self.invalidate(index);
                } else {
                    self.history.push(Entry::Compaction(CompactionRow {
                        id,
                        automatic: false,
                        instructions: None,
                        outcome: Some(outcome),
                        expanded: false,
                    }));
                    self.top = None;
                }
            }
        }
    }

    fn compaction_index(&self, id: CompactionId) -> Option<usize> {
        self.history
            .iter()
            .position(|entry| matches!(entry, Entry::Compaction(row) if row.id == id))
    }

    /// Fold a status request/completion pair into one status row or block.
    pub fn apply_status(&mut self, record: StatusRecord) {
        match record {
            StatusRecord::Requested { id } => {
                if self.status_index(id).is_none() {
                    self.history.push(Entry::Status(StatusRow {
                        id,
                        state: StatusState::Pending,
                    }));
                    self.top = None;
                }
            }
            StatusRecord::Received { id, report } => {
                self.update_status(id, StatusState::Report(report));
            }
            StatusRecord::Failed { id, error } => {
                self.update_status(id, StatusState::Failed(error));
            }
        }
    }

    fn status_index(&self, id: StatusId) -> Option<usize> {
        self.history
            .iter()
            .position(|entry| matches!(entry, Entry::Status(row) if row.id == id))
    }

    fn update_status(&mut self, id: StatusId, state: StatusState) {
        if let Some(index) = self.status_index(id) {
            if let Entry::Status(row) = &mut self.history[index] {
                row.state = state;
            }
            self.invalidate(index);
        } else {
            self.history.push(Entry::Status(StatusRow { id, state }));
            self.top = None;
        }
    }

    pub fn scroll(&mut self, amount: isize) {
        let next = self
            .top
            .unwrap_or(self.max_top)
            .saturating_add_signed(amount);
        self.top = (next < self.max_top).then_some(next);
    }

    pub fn visible(&mut self, width: usize, height: usize) -> Vec<Line<'static>> {
        let reasoning_height = height.saturating_sub(1).clamp(1, 10);
        if self.width != width || self.reasoning_height != reasoning_height {
            self.width = width;
            self.reasoning_height = reasoning_height;
            self.invalidate(0);
        }
        for entry in &mut self.history[self.offsets.len()..] {
            self.offsets.push(self.lines.len());
            match entry {
                Entry::Speaker(label) => speaker(&mut self.lines, label),
                Entry::MessageEnd => self.lines.push(Line::default()),
                Entry::Text(Role::Assistant, text) => {
                    markdown::render(&mut self.lines, text, width)
                }
                Entry::Text(role, text) => {
                    let color = if *role == Role::User { INK } else { DIM };
                    plain(&mut self.lines, text, width, color);
                }
                Entry::Reasoning(row) => row.render(&mut self.lines, width, reasoning_height),
                Entry::Tool(tool) => tool.render(&mut self.lines, width),
                Entry::Compaction(row) => row.render(&mut self.lines, width),
                Entry::Status(row) => row.render(&mut self.lines, width),
            }
        }
        let committed = self.lines.len();
        let streaming = self.streaming.trim_matches(['\r', '\n']);
        if !streaming.is_empty() {
            speaker(&mut self.lines, "Cait");
            markdown::render(&mut self.lines, streaming, width);
            self.lines.push(Line::default());
        }
        if let Some(index) = self.reveal.take() {
            let header = self.offsets[index];
            let end = self.offsets.get(index + 1).copied().unwrap_or(committed);
            let previous = self.top.unwrap_or(self.max_top);
            self.top = Some(previous.max(end.saturating_sub(height)).min(header));
        }
        self.max_top = self.lines.len().saturating_sub(height);
        let top = self.top.unwrap_or(self.max_top).min(self.max_top);
        if top == self.max_top {
            self.top = None;
        }
        let visible = self.lines[top..].iter().take(height).cloned().collect();
        self.lines.truncate(committed);
        visible
    }
}

fn speaker(lines: &mut Vec<Line<'static>>, label: &'static str) {
    if lines.last().is_none_or(|line| !line.spans.is_empty()) {
        lines.push(Line::default());
    }
    lines.push(Line::from(label).fg(GOLD).bold());
}

fn prefixed(lines: &mut Vec<Line<'static>>, text: &str, width: usize, prefix: &'static str) {
    for (index, line) in wrap(text, width.saturating_sub(prefix.width()))
        .into_iter()
        .enumerate()
    {
        let mark = if index == 0 {
            prefix.to_owned()
        } else {
            " ".repeat(prefix.width())
        };
        lines.push(Line::from(vec![mark.fg(GOLD), Span::raw(line)]));
    }
}

fn render_status(lines: &mut Vec<Line<'static>>, report: &StatusReport, width: usize) {
    // Status is a block of its own, like a message: separate it from whatever
    // precedes it, and end it with a blank row so the next speaker does not
    // sit flush against the last bullet.
    if lines.last().is_none_or(|line| !line.spans.is_empty()) {
        lines.push(Line::default());
    }
    lines.push(Line::from("Status · Main").fg(GOLD).bold());
    if !report.summary.is_empty() {
        plain(lines, &report.summary, width, INK);
    }
    for (label, items) in [
        ("Completed", &report.completed),
        ("In progress", &report.in_progress),
        ("Blockers", &report.blockers),
        ("Next steps", &report.next_steps),
    ] {
        lines.push(Line::from(label).fg(GOLD));
        if items.is_empty() {
            lines.push(Line::from("• None").fg(DIM));
        }
        for item in items {
            prefixed(lines, item, width, "• ");
        }
    }
    lines.push(Line::default());
}

fn plain(lines: &mut Vec<Line<'static>>, text: &str, width: usize, color: Color) {
    lines.extend(
        wrap(text, width)
            .into_iter()
            .map(|line| Line::from(line).fg(color)),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_and_committed_markdown_match_after_reflow() {
        let mut transcript = Transcript::default();
        transcript.commit(Message::user("**literal**"));
        transcript.streaming = "**Example**\n```rust\nlet value = 42;".into();
        let draft = transcript.visible(40, 20);
        assert_eq!(
            draft[..6]
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["", "You", "**literal**", "", "Cait", "Example"]
        );
        assert_eq!(draft[7].spans[1], Span::styled("let", GOLD));
        assert_eq!(draft.last(), Some(&Line::default()));
        transcript.streaming.push_str("\n```");
        let narrow = transcript.visible(12, 20);
        assert!(narrow.len() > draft.len());
        transcript.commit(Message::assistant(transcript.streaming.clone()));
        assert_eq!(transcript.visible(12, 20), narrow);
        assert_eq!(transcript.visible(40, 20), draft);
    }

    #[test]
    fn wrap_and_clip_respect_graphemes_and_control_sequences() {
        assert_eq!(wrap("a界界\n\ncd", 3), ["a界", "界", "", "cd"]);
        assert_eq!(clip("e\u{301}界b", 3), "e\u{301}…");
        assert_eq!(clean("\x1b[2J\u{202e}abc"), "�[2J�abc");
    }

    #[test]
    fn status_is_local_and_keeps_history_and_stream_on_reflow() {
        let mut transcript = Transcript::default();
        let usage = Usage {
            input_tokens: 20,
            output_tokens: 5,
            ..Usage::default()
        };
        transcript.commit(Message::assistant("before").with_usage(usage));
        transcript.streaming.push_str("draft");
        transcript.apply_status(StatusRecord::Requested { id: StatusId(0) });
        transcript.apply_status(StatusRecord::Received {
            id: StatusId(0),
            report: StatusReport {
                summary: "Check progress".into(),
                completed: vec!["Built".into()],
                in_progress: vec!["Testing".into()],
                blockers: vec![],
                next_steps: vec!["Ship".into()],
            },
        });
        assert_eq!(transcript.context, Context::Reported(usage));
        for width in [80, 32] {
            let lines = transcript.visible(width, 40);
            assert_eq!(lines[4].style.fg, Some(GOLD));
            assert_eq!(
                lines.iter().map(ToString::to_string).collect::<Vec<_>>(),
                [
                    "",
                    "Cait",
                    "before",
                    "",
                    "Status · Main",
                    "Check progress",
                    "Completed",
                    "• Built",
                    "In progress",
                    "• Testing",
                    "Blockers",
                    "• None",
                    "Next steps",
                    "• Ship",
                    "",
                    "Cait",
                    "draft",
                    "",
                ]
            );
        }
    }

    #[test]
    fn status_is_surrounded_by_newlines_like_a_message() {
        let show = |transcript: &mut Transcript| {
            transcript.apply_status(StatusRecord::Requested { id: StatusId(0) });
            transcript.apply_status(StatusRecord::Received {
                id: StatusId(0),
                report: StatusReport {
                    summary: "Check progress".into(),
                    completed: vec!["Built".into()],
                    in_progress: vec![],
                    blockers: vec![],
                    next_steps: vec![],
                },
            });
        };
        let visible = |transcript: &mut Transcript| {
            transcript
                .visible(60, 40)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        };

        // A status report on its own still opens and closes with a blank row,
        // so it never sits flush against the viewport edge or the next block.
        let mut transcript = Transcript::default();
        show(&mut transcript);
        assert_eq!(
            visible(&mut transcript),
            [
                "",
                "Status · Main",
                "Check progress",
                "Completed",
                "• Built",
                "In progress",
                "• None",
                "Blockers",
                "• None",
                "Next steps",
                "• None",
                "",
            ]
        );

        // Between messages it is padded once, not twice: the trailing blank
        // replaces the one the next speaker would otherwise add.
        let mut transcript = Transcript::default();
        transcript.commit(Message::user("before"));
        show(&mut transcript);
        transcript.commit(Message::assistant("after"));
        assert_eq!(
            visible(&mut transcript),
            [
                "",
                "You",
                "before",
                "",
                "Status · Main",
                "Check progress",
                "Completed",
                "• Built",
                "In progress",
                "• None",
                "Blockers",
                "• None",
                "Next steps",
                "• None",
                "",
                "Cait",
                "after",
                "",
            ]
        );
    }

    #[test]
    fn completed_tools_update_the_matching_row_across_redraws() {
        use cait_core::{ToolCall, ToolOutput, ToolResult};
        let mut transcript = Transcript::default();
        transcript.commit(Message::tool_use(vec![
            ToolCall::new("a", "read", serde_json::json!({"path":"a"})),
            ToolCall::new("b", "read", serde_json::json!({"path":"b"})),
        ]));
        assert_eq!(transcript.visible(40, 10).len(), 2);
        transcript.commit(Message::answers(vec![ToolResult::ok(
            "b",
            "read",
            ToolOutput::text("contents"),
        )]));
        for width in [40, 60] {
            let lines = transcript.visible(width, 10);
            assert_eq!(lines.len(), 2);
            assert_eq!(lines[0].to_string(), "… read • a");
            assert_eq!(lines[1].to_string(), "✓ read • b");
            assert_eq!(lines[1].spans[0].style.fg, Some(GREEN));
            assert_eq!(lines[1].spans[2].style.fg, Some(GOLD));
            assert_eq!(lines[1].spans[4].style.fg, Some(DIM));
        }
        transcript.toggle(1);
        let lines = transcript.visible(40, 10);
        assert_eq!(lines[0].to_string(), "… read • a");
        assert_eq!(lines[1].to_string(), "✓ read • b");
        assert_eq!(lines.last().unwrap().to_string(), "  │ contents");
    }

    #[test]
    fn tool_rows_preview_the_target_on_one_line_and_keep_the_state_visible() {
        use cait_core::{ToolCall, ToolOutput, ToolResult};
        let mut transcript = Transcript::default();
        transcript.commit(Message::tool_use(vec![
            ToolCall::new("a", "read", serde_json::json!({"path":"src/main.rs"})),
            ToolCall::new(
                "b",
                "write",
                serde_json::json!({"path":"notes.txt", "content":"x"}),
            ),
            ToolCall::new("c", "edit", serde_json::json!({"path":"lib.rs"})),
            ToolCall::new(
                "d",
                "bash",
                serde_json::json!({"command":"cargo test\n--all", "workdir":"src"}),
            ),
            ToolCall::new("e", "mcp_search", serde_json::json!({"query":"tool calls"})),
            // Raw JSON text from a provider still gets a parsed preview.
            ToolCall::new("f", "read", serde_json::json!(r#"{"path":"raw.txt"}"#)),
        ]));
        let lines = transcript.visible(80, 20);
        let rows: Vec<String> = lines.iter().map(ToString::to_string).collect();
        assert_eq!(
            rows,
            [
                "… read • src/main.rs",
                "… write • notes.txt",
                "… edit • lib.rs",
                "… bash • cargo test --all",
                "… mcp_search • tool calls",
                "… read • raw.txt",
            ]
        );

        // A long preview is clipped while the status symbol stays visible.
        let narrow = transcript.visible(18, 20);
        assert_eq!(narrow[0].to_string(), "… read • src/main…");

        // Results can supply a preview when the original call was not loaded.
        let mut orphan = Transcript::default();
        orphan.commit(Message::answers(vec![ToolResult::ok(
            "z",
            "write",
            ToolOutput {
                written: vec!["out.txt".into()],
                ..ToolOutput::text("Wrote out.txt")
            },
        )]));
        assert_eq!(orphan.visible(80, 10)[0].to_string(), "✓ write • out.txt");
    }

    #[test]
    fn tools_show_auto_approval_until_their_result_arrives() {
        use cait_core::{ToolCall, ToolOutput, ToolResult};
        let mut transcript = Transcript::default();
        // A review event may arrive before the committed tool call row.
        transcript.review_started("a");
        transcript.commit(Message::tool_use(vec![ToolCall::new(
            "a",
            "write",
            serde_json::json!({}),
        )]));
        assert_eq!(transcript.visible(40, 10)[0].to_string(), "? write");
        transcript.review_finished("a");
        assert_eq!(transcript.visible(40, 10)[0].to_string(), "… write");
        transcript.review_started("a");
        transcript.finish_tool(ToolResult::ok("a", "write", ToolOutput::text("done")));
        assert_eq!(transcript.visible(40, 10)[0].to_string(), "✓ write");
        transcript.review_finished("a");
        assert_eq!(transcript.visible(40, 10)[0].to_string(), "✓ write");
    }

    #[test]
    fn live_reasoning_wraps_clamps_on_resize_and_clears_with_the_stream() {
        let mut transcript = Transcript::default();
        transcript.push_reasoning("\n");
        assert!(transcript.visible(12, 20).is_empty());
        transcript.push_reasoning(&"a".repeat(80));
        assert_eq!(transcript.visible(12, 20).len(), 1);
        transcript.toggle(0);
        assert_eq!(transcript.visible(12, 20).len(), 11);
        transcript.push_reasoning("more");
        let rows = transcript.visible(12, 20);
        assert_eq!(rows.len(), 11);
        assert!(transcript.scroll_reasoning(0, 3));
        assert_eq!(transcript.visible(12, 20)[10].to_string(), "  │ more");
        assert!(!transcript.scroll_reasoning(0, 3));
        assert_eq!(transcript.visible(100, 20).len(), 2);
        assert!(!transcript.scroll_reasoning(0, -3));
        transcript.clear_stream();
        assert!(transcript.visible(100, 20).is_empty());
        assert!(transcript.visible_toggles(20).next().is_none());
    }

    #[test]
    fn history_items_keep_their_place_among_messages() {
        let compaction = CompactionId(0);
        let status = StatusId(0);
        let history = ServerHistory::from_items(vec![
            HistoryItem::Configured(cait_client::ConfiguredEntry {
                provider: "p".into(),
                model: "m".into(),
                context_window: None,
                reasoning: None,
            }),
            HistoryItem::Message(Message::user("first")),
            HistoryItem::Compaction(CompactionRecord::Started {
                id: compaction,
                automatic: true,
                instructions: Some("keep ids".into()),
            }),
            HistoryItem::Compaction(CompactionRecord::Ended {
                id: compaction,
                outcome: CompactionOutcome::Completed {
                    summary: "hidden summary".into(),
                    covered_messages: 1,
                    estimated_tokens: 5,
                },
            }),
            HistoryItem::Message(Message::assistant("second")),
            HistoryItem::Custom(ServerExtension::Status(StatusRecord::Requested {
                id: status,
            })),
            HistoryItem::Custom(ServerExtension::Status(StatusRecord::Received {
                id: status,
                report: StatusReport {
                    summary: "checkpoint reached".into(),
                    completed: vec![],
                    in_progress: vec![],
                    blockers: vec![],
                    next_steps: vec![],
                },
            })),
        ]);
        let mut transcript = Transcript::default();
        transcript.reset(history);
        let text = transcript
            .visible(60, 40)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let at = |needle: &str| text.find(needle).unwrap();
        assert!(!text.contains("model p:m"));
        assert!(!text.contains("hidden summary"));
        assert!(text.contains("✓ compact • 1 message · ~5 tokens · automatic"));
        assert!(at("first") < at("✓ compact"));
        assert!(at("✓ compact") < at("second"));
        assert!(at("second") < at("checkpoint reached"));

        // Compaction details stay folded until the row is expanded.
        transcript.toggle(3);
        let text = transcript
            .visible(60, 40)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("│ keep ids"));
    }

    #[test]
    fn compaction_and_status_lifecycle_items_fold_into_rows() {
        let mut transcript = Transcript::default();
        let first = CompactionId(0);
        transcript.apply_compaction(CompactionRecord::Started {
            id: first,
            automatic: false,
            instructions: Some("Keep dates".into()),
        });
        assert_eq!(
            transcript.visible(60, 10)[0].to_string(),
            "… compact • Keep dates"
        );
        transcript.apply_compaction(CompactionRecord::Ended {
            id: first,
            outcome: CompactionOutcome::Completed {
                summary: "summary".into(),
                covered_messages: 2,
                estimated_tokens: 20,
            },
        });
        let lines = transcript.visible(60, 10);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].to_string(), "✓ compact • 2 messages · ~20 tokens");

        let second = CompactionId(1);
        transcript.apply_compaction(CompactionRecord::Started {
            id: second,
            automatic: true,
            instructions: None,
        });
        transcript.apply_compaction(CompactionRecord::Ended {
            id: second,
            outcome: CompactionOutcome::Failed {
                error: "provider down".into(),
            },
        });
        let lines = transcript.visible(60, 10);
        assert_eq!(lines[1].to_string(), "✗ compact • provider down");

        let status = StatusId(0);
        transcript.apply_status(StatusRecord::Requested { id: status });
        assert_eq!(transcript.visible(60, 10)[2].to_string(), "… status");
        transcript.apply_status(StatusRecord::Received {
            id: status,
            report: StatusReport {
                summary: "Ready".into(),
                completed: vec![],
                in_progress: vec![],
                blockers: vec![],
                next_steps: vec![],
            },
        });
        let text = transcript
            .visible(60, 20)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Status · Main") && text.contains("Ready"));
        assert!(!text.contains("… status"));

        let failed = StatusId(1);
        transcript.apply_status(StatusRecord::Requested { id: failed });
        transcript.apply_status(StatusRecord::Failed {
            id: failed,
            error: "offline".into(),
        });
        assert_eq!(
            transcript.visible(60, 20).last().unwrap().to_string(),
            "✗ status • offline"
        );
    }

    #[test]
    fn commits_replace_stream_and_hidden_parts_stay_hidden() {
        let mut transcript = Transcript {
            streaming: "draft".into(),
            ..Default::default()
        };
        assert!(
            transcript
                .visible(40, 10)
                .iter()
                .any(|line| line.to_string() == "draft")
        );
        transcript.commit(Message::new(
            Role::Assistant,
            vec![
                Part::signature("secret"),
                Part::reasoning("thought"),
                Part::text("final"),
            ],
        ));
        assert_eq!(
            transcript
                .visible(40, 10)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["✓ computing ▸", "", "Cait", "final", ""]
        );
        let header = &transcript.visible(40, 10)[0];
        assert_eq!(header.spans[0].style.fg, Some(GREEN));
        assert_eq!(header.spans[1].style.fg, Some(DIM));
    }
}
