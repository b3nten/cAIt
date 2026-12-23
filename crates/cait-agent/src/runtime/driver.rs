use super::*;
use cait_core::{Role, ToolContext, ToolError, ToolResult};
use futures_util::StreamExt;
use std::{collections::VecDeque, future::pending};
use tokio::{
    sync::mpsc,
    time::{Instant, sleep_until},
};

pub(super) struct Mailbox {
    pub input: mpsc::UnboundedReceiver<Command>,
    pub output: mpsc::UnboundedSender<Event>,
    pub children: mpsc::UnboundedReceiver<EventKind>,
    pub supervisor: Supervisor,
}

enum Input {
    Command(Command),
    Child(Box<EventKind>),
}

async fn receive(mail: &mut Option<Mailbox>) -> Input {
    let Some(mail) = mail else {
        return pending().await;
    };
    tokio::select! {
        cmd = mail.input.recv() => Input::Command(cmd.unwrap_or(Command::Shutdown)),
        Some(news) = mail.children.recv() => Input::Child(Box::new(news)),
    }
}

enum Phase {
    Completion,
    Tool,
    Compaction,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RoundMode {
    Normal,
    Finish,
}

enum Work {
    Turn {
        id: Option<QueueId>,
        kind: PendingKind,
        text: String,
    },
    Retry,
    Compact(String),
}

struct Steering {
    id: Option<QueueId>,
    text: String,
}

pub(super) enum Stop {
    Cancel(CancelScope),
    Error(AgentError),
}

fn turn_outcome<T>(result: &Result<T, Stop>) -> TurnOutcome {
    match result {
        Ok(_) => TurnOutcome::Completed,
        Err(Stop::Cancel(_)) => TurnOutcome::Cancelled,
        Err(Stop::Error(_)) => TurnOutcome::Failed,
    }
}

impl From<Stop> for AgentError {
    fn from(stop: Stop) -> Self {
        match stop {
            Stop::Cancel(_) => Self::Cancelled,
            Stop::Error(e) => e,
        }
    }
}

pub(super) struct Driver {
    agent: Agent,
    mail: Option<Mailbox>,
    queued: VecDeque<Work>,
    token_correction: u32,
    steering: Vec<Steering>,
    next_queue_id: u64,
    next_compaction: u64,
    changes: Vec<SettingsChange>,
}

impl Drop for Driver {
    fn drop(&mut self) {
        self.agent.cancel.cancel();
    }
}

impl Driver {
    pub fn direct(mut agent: Agent) -> Self {
        agent.cancel = agent.cancel.child();
        let next_compaction = agent.history_items.next_compaction_id().get();
        Self {
            agent,
            mail: None,
            queued: VecDeque::new(),
            token_correction: 0,
            steering: vec![],
            next_queue_id: 0,
            next_compaction,
            changes: vec![],
        }
    }

    pub fn actor(agent: Agent, mail: Mailbox) -> Self {
        let next_compaction = agent.history_items.next_compaction_id().get();
        Self {
            agent,
            mail: Some(mail),
            queued: VecDeque::new(),
            token_correction: 0,
            steering: vec![],
            next_queue_id: 0,
            next_compaction,
            changes: vec![],
        }
    }

    fn emit(&self, kind: EventKind) {
        if let Some(mail) = &self.mail {
            let _ = mail.output.send(Event::new(self.agent.id, kind));
        }
    }

    fn commit(&mut self, content: Message) {
        self.agent.history.push(Arc::new(content.clone()));
        self.agent
            .history_items
            .push(HistoryItem::Message(content.clone()));
        self.emit(EventKind::Committed { content });
    }

    fn next_compaction_id(&mut self) -> CompactionId {
        let id = CompactionId(self.next_compaction);
        self.next_compaction = self.next_compaction.saturating_add(1);
        id
    }

    fn next_queue_id(&mut self) -> QueueId {
        let id = QueueId(self.next_queue_id);
        self.next_queue_id = self.next_queue_id.saturating_add(1);
        id
    }

    fn pending(&self) -> Vec<PendingMessage> {
        let steering = self.steering.iter().filter_map(|item| {
            item.id.map(|id| PendingMessage {
                id,
                kind: PendingKind::Interject,
                text: item.text.clone(),
            })
        });
        let queued = self.queued.iter().filter_map(|work| match work {
            Work::Turn {
                id: Some(id),
                kind,
                text,
            } => Some(PendingMessage {
                id: *id,
                kind: *kind,
                text: text.clone(),
            }),
            _ => None,
        });
        steering.chain(queued).collect()
    }

    fn publish_pending(&self) {
        self.emit(EventKind::QueueUpdated {
            pending: self.pending(),
        });
    }

    fn queue_turn(&mut self, text: String, kind: PendingKind) -> QueueId {
        let id = self.next_queue_id();
        self.queued.push_back(Work::Turn {
            id: Some(id),
            kind,
            text,
        });
        self.publish_pending();
        id
    }

    fn steer(&mut self, text: String) {
        let id = self.next_queue_id();
        self.steering.push(Steering { id: Some(id), text });
        self.publish_pending();
    }

    fn take_steering(&mut self) -> Vec<Steering> {
        std::mem::take(&mut self.steering)
    }

    fn drain_steering(&mut self) -> Vec<String> {
        let steering = self.take_steering();
        if steering.iter().any(|item| item.id.is_some()) {
            self.publish_pending();
        }
        steering.into_iter().map(|item| item.text).collect()
    }

    fn drop_queued(&mut self, id: QueueId) {
        let steering = self.steering.len();
        self.steering.retain(|item| item.id != Some(id));
        let mut removed = self.steering.len() != steering;
        if let Some(index) = self
            .queued
            .iter()
            .position(|work| matches!(work, Work::Turn { id: Some(queued), .. } if *queued == id))
        {
            self.queued.remove(index);
            removed = true;
        }
        if removed {
            self.publish_pending();
        } else {
            self.emit(EventKind::QueueDropRejected {
                id,
                reason: "message already sent".into(),
            });
        }
    }

    fn configure(&mut self, change: SettingsChange) {
        if let Some(name) = change.model {
            let resolved = self
                .agent
                .models
                .as_ref()
                .ok_or_else(|| "this agent has a fixed model".to_owned())
                .and_then(|models| models.resolve(&name).map_err(|e| e.to_string()));
            match resolved {
                Ok(model) => {
                    self.agent.model = model;
                    self.token_correction = 0;
                }
                Err(reason) => return self.emit(EventKind::ConfigureFailed { reason }),
            }
        }
        if let Some(level) = change.reasoning {
            self.agent.request.reasoning = Some(level);
        }
        if let Some(mail) = &self.mail {
            mail.supervisor.update(&self.agent);
        }
        let (model, provider, context_window) = {
            let spec = self.agent.model.spec();
            (
                spec.name.clone(),
                spec.provider.clone(),
                spec.context_window,
            )
        };
        let reasoning = self.agent.request.reasoning;
        self.agent
            .history_items
            .push(HistoryItem::Configured(ConfiguredEntry {
                provider: provider.clone(),
                model: model.clone(),
                context_window,
                reasoning,
            }));
        self.emit(EventKind::Configured {
            model,
            provider,
            context_window,
            reasoning,
        });
    }

    fn flush_changes(&mut self) {
        for change in std::mem::take(&mut self.changes) {
            self.configure(change);
        }
    }

    fn child(&mut self, news: EventKind, active: bool) {
        let notice = match &news {
            EventKind::ChildSaid { child, text } => {
                Some(format!("<subagent id=\"{child}\">\n{text}\n</subagent>"))
            }
            EventKind::ChildStopped {
                child,
                error: Some(error),
            } => Some(format!("Subagent {child} failed: {error}")),
            _ => None,
        };
        self.emit(news);
        if let Some(text) = notice {
            if active {
                self.steering.push(Steering { id: None, text });
            } else {
                self.queued.push_back(Work::Turn {
                    id: None,
                    kind: PendingKind::Interject,
                    text,
                });
            }
        }
    }

    pub async fn listen(mut self) {
        let mut turn = TurnId::FIRST;
        while !self.agent.cancel.is_cancelled() {
            if let Some(work) = self.queued.pop_front() {
                if matches!(&work, Work::Turn { id: Some(_), .. }) {
                    self.publish_pending();
                }
                let (outcome, reason) = match work {
                    Work::Turn { text, .. } => {
                        let current = turn;
                        self.emit(EventKind::TurnStarted { turn: current });
                        turn = turn.following();
                        let result = self.turn(text).await;
                        let outcome = turn_outcome(&result);
                        self.emit(EventKind::TurnFinished {
                            turn: current,
                            outcome,
                        });
                        (result.map(drop), IdleReason::TurnComplete)
                    }
                    Work::Retry => {
                        let current = turn;
                        self.emit(EventKind::TurnStarted { turn: current });
                        turn = turn.following();
                        let result = self.retry().await;
                        let outcome = turn_outcome(&result);
                        self.emit(EventKind::TurnFinished {
                            turn: current,
                            outcome,
                        });
                        (result.map(drop), IdleReason::TurnComplete)
                    }
                    Work::Compact(instructions) => {
                        let deadline = self
                            .agent
                            .limits
                            .max_duration
                            .map(|duration| Instant::now() + duration);
                        let result = self.compact(deadline, Some(&instructions)).await;
                        self.flush_changes();
                        (result.map(drop), IdleReason::AwaitingInput)
                    }
                };
                let steering = self.take_steering();
                if !steering.is_empty() {
                    for item in steering {
                        self.queued.push_back(Work::Turn {
                            id: item.id,
                            kind: PendingKind::Interject,
                            text: item.text,
                        });
                    }
                    self.publish_pending();
                }
                match outcome {
                    Err(Stop::Cancel(CancelScope::All)) => break,
                    Err(Stop::Error(e)) => self.emit(EventKind::Failed {
                        error: e.to_string(),
                    }),
                    _ => (),
                }
                self.emit(EventKind::Idle { reason });
                continue;
            }
            tokio::select! {
                _ = self.agent.cancel.cancelled() => break,
                input = receive(&mut self.mail) => match input {
                    Input::Child(news) => self.child(*news, false),
                    Input::Command(cmd) => match cmd {
                        Command::Say { text } => {
                            self.queue_turn(text, PendingKind::Say);
                        }
                        Command::Interject { text } => {
                            self.queue_turn(text, PendingKind::Interject);
                        }
                        Command::DropQueued { id } => self.drop_queued(id),
                        Command::Retry => self.queued.push_back(Work::Retry),
                        Command::Compact { instructions } => {
                            self.queued.push_back(Work::Compact(instructions));
                        }
                        Command::Configure{settings} => self.configure(settings),
                        Command::Shutdown | Command::Cancel{scope:CancelScope::All} => break,
                        Command::Cancel{..} => (),
                    }
                }
            }
        }
        self.agent.cancel.cancel();
        self.emit(EventKind::Idle {
            reason: IdleReason::Shutdown,
        });
    }

    // Keep the same future pinned while handling non-interrupting commands.
    // In particular, receiving a Say must not restart a provider or tool.
    async fn wait<T>(
        &mut self,
        deadline: Option<Instant>,
        phase: Phase,
        work: impl Future<Output = T>,
    ) -> Result<T, Stop> {
        tokio::pin!(work);
        let timeout = async {
            match deadline {
                Some(deadline) => sleep_until(deadline).await,
                None => pending().await,
            }
        };
        tokio::pin!(timeout);
        loop {
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(Stop::Error(AgentError::Timeout));
            }
            tokio::select! {
                biased;
                _ = self.agent.cancel.cancelled() => return Err(Stop::Cancel(CancelScope::All)),
                _ = &mut timeout => return Err(Stop::Error(AgentError::Timeout)),
                input = receive(&mut self.mail) => match input {
                    Input::Child(news) => self.child(*news, true),
                    Input::Command(cmd) => match cmd {
                        Command::Say { text } => {
                            self.queue_turn(text, PendingKind::Say);
                        }
                        Command::Interject{text} => {
                            self.steer(text);
                            // Guidance interrupts generation, never a tool with
                            // side effects. It lands after the answers either way.
                            if matches!(phase, Phase::Completion) {
                                return Err(Stop::Cancel(CancelScope::Round));
                            }
                        }
                        Command::DropQueued { id } => self.drop_queued(id),
                        Command::Retry => self.queued.push_back(Work::Retry),
                        Command::Compact { instructions } => {
                            self.queued.push_back(Work::Compact(instructions));
                        }
                        Command::Configure{settings} => self.changes.push(settings),
                        Command::Cancel{scope} => return Err(Stop::Cancel(scope)),
                        Command::Shutdown => return Err(Stop::Cancel(CancelScope::All)),
                    }
                },
                value = &mut work => return Ok(value),
            }
        }
    }

    pub async fn turn(&mut self, text: String) -> Result<Run, Stop> {
        self.run_turn(Some(text)).await
    }

    async fn retry(&mut self) -> Result<Run, Stop> {
        self.run_turn(None).await
    }

    async fn run_turn(&mut self, text: Option<String>) -> Result<Run, Stop> {
        let limits = self.agent.limits;
        let deadline = limits
            .max_duration
            .map(|duration| Instant::now() + duration);
        if let Some(checkpoint) = &self.agent.checkpoint {
            checkpoint
                .validate(&self.agent.history)
                .map_err(Stop::Error)?;
        }
        let turn_start = self.agent.history.len();
        let resume = text.is_none();
        if let Some(text) = text {
            self.commit(Message::user(text));
        }
        let mut rounds = 0u32;
        loop {
            let mode = if limits.max_rounds.is_some_and(|max| rounds >= max) {
                RoundMode::Finish
            } else {
                RoundMode::Normal
            };
            rounds = rounds.saturating_add(1);
            let step = self
                .round(
                    deadline,
                    turn_start,
                    mode,
                    rounds == 1,
                    resume && rounds == 1,
                )
                .await;
            self.flush_changes();
            match step {
                Ok(step) if step.is_finished() && self.steering.is_empty() => {
                    return Ok(Run {
                        messages: self.agent.history.clone(),
                        history: self.agent.history_items.clone(),
                        checkpoint: self.agent.checkpoint.clone(),
                        answer: step.assistant,
                        rounds,
                    });
                }
                Ok(_) | Err(Stop::Cancel(CancelScope::Round)) => (),
                Err(stop) => return Err(stop),
            }
            for text in self.drain_steering() {
                self.commit(Message::user(text));
            }
        }
    }

    fn request(&self, checkpoint: Option<&Checkpoint>) -> Result<CompletionRequest, Stop> {
        let messages = self
            .agent
            .compactor
            .context(
                &self.agent.history,
                checkpoint,
                self.agent.model.spec().context_window,
            )
            .map_err(Stop::Error)?;
        cait_core::check(&messages).map_err(|error| Stop::Error(error.into()))?;
        Ok(CompletionRequest {
            messages,
            tools: self.agent.tools.specs(),
            ..self.agent.request.clone()
        })
    }

    async fn compact(
        &mut self,
        deadline: Option<Instant>,
        instructions: Option<&str>,
    ) -> Result<CompletionRequest, Stop> {
        let previous = self.agent.checkpoint.clone();
        let covered = previous
            .as_ref()
            .map_or(0, |checkpoint| checkpoint.covered_messages);
        if self.agent.history.len() <= covered {
            return Err(Stop::Error(AgentError::Compaction(
                "no new history to compact".into(),
            )));
        }
        let id = self.next_compaction_id();
        let automatic = instructions.is_none();
        let preview = instructions
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned);
        self.agent
            .history_items
            .push(HistoryItem::Compaction(CompactionRecord::Started {
                id,
                automatic,
                instructions: preview.clone(),
            }));
        self.emit(EventKind::CompactionStarted {
            id,
            automatic,
            instructions: preview,
        });
        let model = self.agent.model.clone();
        let history = self.agent.history.clone();
        let result = self
            .compact_work(deadline, model, history, previous, covered, instructions)
            .await;
        let outcome = match &result {
            Ok((_, outcome)) => outcome.clone(),
            Err(Stop::Cancel(_)) => CompactionOutcome::Cancelled,
            Err(Stop::Error(error)) => CompactionOutcome::Failed {
                error: error.to_string(),
            },
        };
        self.agent
            .history_items
            .push(HistoryItem::Compaction(CompactionRecord::Ended {
                id,
                outcome: outcome.clone(),
            }));
        self.emit(EventKind::CompactionEnded { id, outcome });
        match result {
            Ok((request, _)) => Ok(request),
            Err(stop) => Err(stop),
        }
    }

    async fn compact_work(
        &mut self,
        deadline: Option<Instant>,
        model: Arc<dyn Model>,
        history: Vec<Arc<Message>>,
        previous: Option<Checkpoint>,
        covered: usize,
        instructions: Option<&str>,
    ) -> Result<(CompletionRequest, CompactionOutcome), Stop> {
        let compactor = self.agent.compactor.clone();
        let work = compactor.compact(model.as_ref(), &history, previous.as_ref(), instructions);
        let checkpoint = self
            .wait(deadline, Phase::Compaction, work)
            .await?
            .map_err(Stop::Error)?;
        checkpoint.validate(&history).map_err(Stop::Error)?;
        if checkpoint.covered_messages <= covered {
            return Err(Stop::Error(AgentError::Compaction(
                "checkpoint did not advance".into(),
            )));
        }
        let request = self.request(Some(&checkpoint))?;
        let estimated_tokens = compaction::estimate(&request);
        if model
            .spec()
            .context_window
            .is_some_and(|limit| limit > 0 && estimated_tokens >= limit)
        {
            return Err(Stop::Error(AgentError::Compaction(
                "checkpoint and remaining context still exceed the model window".into(),
            )));
        }
        let outcome = CompactionOutcome::Completed {
            summary: checkpoint.summary.clone(),
            covered_messages: checkpoint.covered_messages,
            estimated_tokens,
        };
        self.agent.checkpoint = Some(checkpoint);
        self.token_correction = 0;
        Ok((request, outcome))
    }

    pub async fn step(&mut self, deadline: Option<Instant>) -> Result<Step, Stop> {
        cait_core::check(&self.agent.history).map_err(|error| Stop::Error(error.into()))?;
        let request = CompletionRequest {
            messages: self.agent.history.clone(),
            tools: self.agent.tools.specs(),
            ..self.agent.request.clone()
        };
        self.execute(deadline, request, RoundMode::Normal).await
    }

    async fn round(
        &mut self,
        deadline: Option<Instant>,
        turn_start: usize,
        mode: RoundMode,
        opening: bool,
        resume: bool,
    ) -> Result<Step, Stop> {
        let mut request = self.request(self.agent.checkpoint.as_ref())?;
        let window = self.agent.model.spec().context_window;
        let covered = self
            .agent
            .checkpoint
            .as_ref()
            .map_or(0, |checkpoint| checkpoint.covered_messages);
        let used = compaction::estimate(&request).saturating_add(self.token_correction);
        if self.agent.history.len().saturating_sub(covered) > 1
            && self.agent.compactor.should_compact(&request, window, used)
        {
            request = self.compact(deadline, None).await?;
            if self
                .agent
                .checkpoint
                .as_ref()
                .is_some_and(|checkpoint| checkpoint.covered_messages > turn_start)
            {
                let original = self.agent.history[turn_start].text();
                let mut resume = String::from(match mode {
                    RoundMode::Normal => {
                        "Continue the unfinished task from the checkpoint and recent results. \
                         Do not repeat completed work."
                    }
                    RoundMode::Finish => "Use the checkpoint and recent results for your answer.",
                });
                let budget = window.map_or(4096, |limit| (limit as usize / 2).min(4096));
                if original.len() <= budget {
                    resume.push_str("\nOriginal user request:\n");
                    resume.push_str(&original);
                }
                request.messages.push(Arc::new(Message::user(resume)));
            }
            for text in self.drain_steering() {
                let message = Message::user(text);
                request.messages.push(Arc::new(message.clone()));
                self.commit(message);
            }
        }
        if resume
            && self
                .agent
                .history
                .last()
                .is_some_and(|message| message.role == Role::Assistant)
        {
            request.messages.push(Arc::new(Message::user(
                "Continue the interrupted turn from the saved history. Do not repeat completed \
                 work.",
            )));
        }
        if opening && let Some(context) = &self.agent.context {
            // The turn's facts travel with this request and no other: the
            // transcript keeps what the user and the model said, so the model
            // is never handed an old clock as though it were the current one.
            let spec = self.agent.model.spec();
            let text = context.refresh(&format!("{}/{}", spec.provider, spec.name));
            if !text.trim().is_empty() {
                request.messages.push(Arc::new(Message::user(text)));
            }
        }
        if mode == RoundMode::Finish {
            request.tools.clear();
            request.messages.push(Arc::new(Message::user(
                "The tool round limit has been reached. Give your final answer now without calling \
                 tools. Use the results so far and clearly identify any unfinished work or blockers.",
            )));
        }
        self.execute(deadline, request, mode).await
    }

    async fn execute(
        &mut self,
        deadline: Option<Instant>,
        request: CompletionRequest,
        mode: RoundMode,
    ) -> Result<Step, Stop> {
        let model = self.agent.model.clone();
        let tools = self.agent.tools.clone();
        let failed = |e: cait_core::ModelError| Stop::Error(e.into());
        use cait_core::Reasoning;
        if !matches!(
            request.reasoning,
            None | Some(Reasoning::Off | Reasoning::Budget(0))
        ) {
            self.emit(EventKind::ReasoningRequested);
        }
        let mut stream = self
            .wait(deadline, Phase::Completion, model.stream(&request))
            .await?
            .map_err(failed)?;
        loop {
            match self.wait(deadline, Phase::Completion, stream.next()).await {
                Ok(Some(delta)) => self.emit(EventKind::Delta {
                    delta: delta.map_err(failed)?,
                }),
                Ok(None) => break,
                Err(stop) => {
                    if !stream.partial().is_blank() {
                        self.commit(stream.partial().clone());
                    }
                    return Err(stop);
                }
            }
        }
        // The stream is exhausted. Don't let a just-arrived command discard
        // its authoritative end message between the final delta and commit.
        let mut assistant = stream.finish().await.map_err(failed)?;
        if mode == RoundMode::Finish && (assistant.is_tool_use() || assistant.is_blank()) {
            let text = assistant.text();
            let answer = if text.trim().is_empty() {
                "The round limit was reached before the model provided a final answer.".to_owned()
            } else {
                text
            };
            assistant = Message {
                usage: assistant.usage,
                ..Message::assistant(answer)
            };
        }
        if let Some(usage) = assistant.usage {
            let answer_tokens = compaction::message_tokens(&assistant) as u32;
            let measured = usage.input_tokens.saturating_add(usage.output_tokens);
            let estimated = compaction::estimate(&request).saturating_add(answer_tokens);
            self.token_correction = measured.saturating_sub(estimated);
        }
        self.commit(assistant.clone());
        let history = assistant
            .tool_calls()
            .next()
            .is_some()
            .then(|| Arc::new(self.agent.history.clone()))
            .unwrap_or_default();
        let mut stop = None;
        // Keep the combined base64 payload of a tool round below the 16 MiB frame limit.
        let mut remaining = 8 * 1024 * 1024usize;
        let mut results = vec![];
        for call in assistant.tool_calls() {
            self.emit(EventKind::ToolRequested { call: call.clone() });
            let mut ctx = ToolContext::new(self.agent.cancel.child()).with_history(history.clone());
            ctx.input = Some(self.agent.model.spec().input);
            let cancelled = || ToolResult::new(&call.id, &call.name, Err(ToolError::Cancelled));
            let mut result = if stop.is_some() {
                cancelled()
            } else {
                match self
                    .wait(deadline, Phase::Tool, tools.execute(call, &ctx))
                    .await
                {
                    Ok(result) => result,
                    Err(reason) => {
                        ctx.cancel.cancel();
                        stop = Some(reason);
                        cancelled()
                    }
                }
            };
            // Even a custom executor cannot accidentally orphan a call.
            result.id.clone_from(&call.id);
            result.tool.clone_from(&call.name);
            let size: usize = result.output.attachments.iter().map(|a| a.data.len()).sum();
            if size > remaining {
                result = ToolResult::new(
                    &call.id,
                    &call.name,
                    Err(ToolError::failed(
                        "attachment budget exceeded; read this file in a separate round",
                    )),
                );
            } else {
                remaining -= size;
            }
            self.emit(EventKind::ToolFinished(result.clone()));
            results.push(result);
        }
        let answers = (!results.is_empty()).then(|| Message::answers(results));
        if let Some(message) = &answers {
            self.commit(message.clone());
        }
        if let Some(reason) = stop {
            return Err(reason);
        }
        Ok(Step { assistant, answers })
    }
}
