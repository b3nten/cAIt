use super::*;
use cait_core::{DeniedBy, Role, ToolCall, ToolContext, ToolResult, ToolSpec};
use std::{collections::BTreeMap, sync::Mutex};
use tokio::sync::mpsc;

/// Children start with empty history. No tools are delegated unless named.
#[derive(Debug, Clone)]
pub struct SpawnSpec {
    pub task: String,
    pub system: Option<String>,
    pub tools: Vec<String>,
}

impl SpawnSpec {
    pub fn new(task: impl Into<String>) -> Self {
        Self {
            task: task.into(),
            system: None,
            tools: vec![],
        }
    }

    pub fn with_system(mut self, system: impl Into<String>) -> Self {
        self.system = Some(system.into());
        self
    }

    pub fn with_tools(mut self, tools: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.tools = tools.into_iter().map(Into::into).collect();
        self
    }
}

// Filtering the request alone is insufficient: a provider can still emit a
// call it wasn't offered. Keep the parent's executor (including its policy)
// behind the exact same allowlist used to advertise capabilities.
struct Restricted {
    parent: Arc<dyn ToolExecutor>,
    specs: Vec<ToolSpec>,
}

#[async_trait::async_trait]
impl ToolExecutor for Restricted {
    fn specs(&self) -> Vec<ToolSpec> {
        self.specs.clone()
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolResult {
        if !self.specs.iter().any(|s| s.name == call.name) {
            return ToolResult::denied(
                &call.id,
                &call.name,
                DeniedBy::Policy,
                "tool not delegated to this agent",
            );
        }
        self.parent.execute(call, ctx).await
    }
}

struct Child {
    commands: mpsc::UnboundedSender<Command>,
    last: Option<String>,
    pending: usize,
}

struct Registry {
    template: Agent,
    children: BTreeMap<ThreadId, Child>,
}

#[derive(Clone)]
pub struct Supervisor {
    registry: Arc<Mutex<Registry>>,
    news: mpsc::UnboundedSender<EventKind>,
}

impl Supervisor {
    pub(super) fn new(agent: &Agent, news: mpsc::UnboundedSender<EventKind>) -> Self {
        let mut template = agent.clone();
        template.history.clear();
        template.checkpoint = None;
        template.models = None;
        Self {
            registry: Arc::new(Mutex::new(Registry {
                template,
                children: BTreeMap::new(),
            })),
            news,
        }
    }

    pub(super) fn update(&self, agent: &Agent) {
        let mut reg = self.registry.lock().unwrap();
        reg.template.model = agent.model.clone();
        reg.template.request.reasoning = agent.request.reasoning;
    }

    pub fn spawn(&self, spec: SpawnSpec) -> Result<ThreadId, String> {
        let mut agent = self.registry.lock().unwrap().template.clone();
        if agent.cancel.is_cancelled() {
            return Err("parent stopped".into());
        }
        let mut specs = agent.tools.specs();
        for name in &spec.tools {
            if !specs.iter().any(|s| s.name == *name) {
                return Err(format!("parent has no tool {name:?}"));
            }
        }
        specs.retain(|s| spec.tools.contains(&s.name));
        agent.tools = Arc::new(Restricted {
            parent: agent.tools,
            specs,
        });
        if let Some(system) = spec.system {
            agent.request.system = Some(system);
        }
        let mut reg = self.registry.lock().unwrap();
        let mut child = reg
            .children
            .keys()
            .next_back()
            .copied()
            .unwrap_or_default()
            .following();
        if child == agent.id {
            child = child.following();
        }
        let mut handle = Thread::spawn(agent.with_id(child));
        reg.children.insert(
            child,
            Child {
                commands: handle.commands(),
                last: None,
                pending: 1,
            },
        );
        let _ = self.news.send(EventKind::ChildSpawned { child });
        handle.say(spec.task);
        drop(reg);
        let supervisor = self.clone();
        tokio::spawn(async move {
            let mut error = None;
            let mut reply = None;
            while let Some(event) = handle.next().await {
                match event.kind {
                    EventKind::Committed { content }
                        if content.role == Role::Assistant && !content.is_tool_use() =>
                    {
                        reply = Some(content.text())
                    }
                    EventKind::Failed { error: reason } => {
                        error = Some(reason);
                        handle.shutdown();
                    }
                    EventKind::Idle {
                        reason: IdleReason::TurnComplete,
                    } => {
                        let mut reg = supervisor.registry.lock().unwrap();
                        let entry = reg.children.get_mut(&child).unwrap();
                        entry.pending = entry.pending.saturating_sub(1);
                        if let Some(text) = reply.take().filter(|_| error.is_none()) {
                            entry.last = Some(text.clone());
                            let _ = supervisor.news.send(EventKind::ChildSaid { child, text });
                        }
                    }
                    _ => (),
                }
            }
            supervisor
                .registry
                .lock()
                .unwrap()
                .children
                .get_mut(&child)
                .unwrap()
                .pending = 0;
            let _ = supervisor
                .news
                .send(EventKind::ChildStopped { child, error });
        });
        Ok(child)
    }

    pub fn say(&self, child: ThreadId, text: impl Into<String>) -> bool {
        let mut reg = self.registry.lock().unwrap();
        let Some(entry) = reg.children.get_mut(&child) else {
            return false;
        };
        if entry
            .commands
            .send(Command::Say { text: text.into() })
            .is_err()
        {
            return false;
        }
        entry.pending += 1;
        true
    }

    pub fn stop(&self, child: ThreadId) -> bool {
        self.registry
            .lock()
            .unwrap()
            .children
            .get(&child)
            .is_some_and(|c| c.commands.send(Command::Shutdown).is_ok())
    }

    pub fn children(&self) -> Vec<ThreadId> {
        self.registry
            .lock()
            .unwrap()
            .children
            .keys()
            .copied()
            .collect()
    }

    pub fn running(&self) -> Vec<ThreadId> {
        self.registry
            .lock()
            .unwrap()
            .children
            .iter()
            .filter_map(|(id, c)| (c.pending > 0).then_some(*id))
            .collect()
    }

    pub fn last(&self, child: ThreadId) -> Option<String> {
        self.registry
            .lock()
            .unwrap()
            .children
            .get(&child)
            .and_then(|c| c.last.clone())
    }
}
