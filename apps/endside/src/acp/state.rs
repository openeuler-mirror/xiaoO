use std::collections::{HashMap, VecDeque};
use std::{io, path::PathBuf};

use agent_client_protocol::schema::v1 as acp;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use xiaoo_shared::gateway::controlled_limits::ControlledLimits;
use xiaoo_shared::gateway::controlled_state::{
    PortableContext, PortableMessage, PortableTodo, PortableTodoStatus, ResponsesContinuation,
};

pub const STATE_FORMAT: &str = "xiaoo-acp-conversation";
pub const STATE_VERSION: u32 = 1;
pub const RESPONSES_STATE_VERSION: u32 = 2;
const STATE_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize, agent_client_protocol::JsonRpcRequest)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[request(method = "_org.openeuler.xiaoo/session/export", response = Value)]
pub struct ExportRequest {
    pub session_id: acp::SessionId,
}

#[derive(Clone, Debug, Deserialize, Serialize, agent_client_protocol::JsonRpcRequest)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[request(method = "_org.openeuler.xiaoo/session/import", response = acp::NewSessionResponse)]
pub struct ImportRequest {
    pub state: Value,
    pub cwd: PathBuf,
    pub mcp_servers: Vec<acp::McpServer>,
    pub model_profile: Option<String>,
    pub role_profile: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Conversation {
    pub format: String,
    pub version: u32,
    pub model_profile: String,
    pub messages: Vec<PortableMessage>,
    pub plan: Vec<PortableTodo>,
    pub history: Vec<HistoryEvent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub responses: Option<ResponsesContinuation>,
}

#[derive(Debug)]
pub enum EncodeError {
    IncompleteHistory,
    Serialization,
    SizeLimit,
}

impl Conversation {
    pub fn decode(raw: &Value) -> anyhow::Result<Self> {
        check_size(raw)?;
        let state = Self::deserialize(raw)?;
        anyhow::ensure!(
            state.format == STATE_FORMAT
                && match state.version {
                    STATE_VERSION => state.responses.is_none(),
                    RESPONSES_STATE_VERSION => state.responses.is_some(),
                    _ => false,
                },
            "unsupported portable state format or version"
        );
        Ok(state)
    }

    pub fn encode(
        profile: &str,
        context: PortableContext,
        history: &History,
    ) -> Result<Value, EncodeError> {
        history
            .ensure_complete()
            .map_err(|_| EncodeError::IncompleteHistory)?;
        let mut raw = serde_json::to_value(Self {
            format: STATE_FORMAT.into(),
            version: if context.responses.is_some() {
                RESPONSES_STATE_VERSION
            } else {
                STATE_VERSION
            },
            model_profile: profile.into(),
            messages: context.messages,
            plan: context.plan,
            history: Vec::new(),
            responses: context.responses,
        })
        .map_err(|_| EncodeError::Serialization)?;
        let first = if history.uses_portable_budget() {
            let budget = remaining_size(&raw, STATE_BYTES).map_err(|_| EncodeError::SizeLimit)?;
            history.fitting_suffix(budget).0
        } else {
            0
        };
        raw["history"] = history
            .json_from(first)
            .map_err(|_| EncodeError::Serialization)?;
        check_size(&raw).map_err(|_| EncodeError::SizeLimit)?;
        Ok(raw)
    }
}

fn check_size(raw: &Value) -> anyhow::Result<()> {
    remaining_size(raw, STATE_BYTES)?;
    Ok(())
}

fn remaining_size(value: &impl Serialize, budget: usize) -> serde_json::Result<usize> {
    struct SizeBudget(usize);

    impl io::Write for SizeBudget {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 = self
                .0
                .checked_sub(bytes.len())
                .ok_or_else(|| io::Error::other("portable state exceeds size limit"))?;
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut remaining = SizeBudget(budget);
    serde_json::to_writer(&mut remaining, value)?;
    Ok(remaining.0)
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum HistoryEvent {
    User {
        text: String,
    },
    Assistant {
        text: String,
    },
    Thought {
        text: String,
    },
    ToolCall {
        id: String,
        title: String,
        kind: ToolKind,
    },
    ToolStatus {
        id: String,
        status: ToolStatus,
    },
    Plan {
        entries: Vec<PortableTodo>,
    },
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    Execute,
    Read,
    Edit,
    Search,
    Think,
    Other,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    InProgress,
    Completed,
    Failed,
}

impl HistoryEvent {
    pub fn capture(update: &acp::SessionUpdate) -> Option<Self> {
        match update {
            acp::SessionUpdate::AgentMessageChunk(chunk) => {
                text_chunk(chunk).map(|text| Self::Assistant { text })
            }
            acp::SessionUpdate::AgentThoughtChunk(chunk) => {
                text_chunk(chunk).map(|text| Self::Thought { text })
            }
            acp::SessionUpdate::ToolCall(call) => Some(Self::ToolCall {
                id: call.tool_call_id.to_string(),
                title: call.title.clone(),
                kind: match call.kind {
                    acp::ToolKind::Execute => ToolKind::Execute,
                    acp::ToolKind::Read => ToolKind::Read,
                    acp::ToolKind::Edit => ToolKind::Edit,
                    acp::ToolKind::Search => ToolKind::Search,
                    acp::ToolKind::Think => ToolKind::Think,
                    _ => ToolKind::Other,
                },
            }),
            acp::SessionUpdate::ToolCallUpdate(update) => Some(Self::ToolStatus {
                id: update.tool_call_id.to_string(),
                status: match update.fields.status? {
                    acp::ToolCallStatus::InProgress => ToolStatus::InProgress,
                    acp::ToolCallStatus::Completed => ToolStatus::Completed,
                    acp::ToolCallStatus::Failed => ToolStatus::Failed,
                    _ => return None,
                },
            }),
            acp::SessionUpdate::Plan(plan) => Some(Self::Plan {
                entries: plan
                    .entries
                    .iter()
                    .map(|entry| PortableTodo {
                        id: None,
                        content: entry.content.clone(),
                        status: match entry.status {
                            acp::PlanEntryStatus::Completed => PortableTodoStatus::Completed,
                            acp::PlanEntryStatus::InProgress => PortableTodoStatus::InProgress,
                            _ => PortableTodoStatus::Pending,
                        },
                    })
                    .collect(),
            }),
            _ => None,
        }
    }

    pub fn replay(&self) -> acp::SessionUpdate {
        let chunk = |text: &String| acp::ContentChunk::new(text.clone().into());
        match self {
            Self::User { text } => acp::SessionUpdate::UserMessageChunk(chunk(text)),
            Self::Assistant { text } => acp::SessionUpdate::AgentMessageChunk(chunk(text)),
            Self::Thought { text } => acp::SessionUpdate::AgentThoughtChunk(chunk(text)),
            Self::ToolCall { id, title, kind } => acp::SessionUpdate::ToolCall(
                acp::ToolCall::new(acp::ToolCallId::new(id.as_str()), title).kind(match kind {
                    ToolKind::Execute => acp::ToolKind::Execute,
                    ToolKind::Read => acp::ToolKind::Read,
                    ToolKind::Edit => acp::ToolKind::Edit,
                    ToolKind::Search => acp::ToolKind::Search,
                    ToolKind::Think => acp::ToolKind::Think,
                    ToolKind::Other => acp::ToolKind::Other,
                }),
            ),
            Self::ToolStatus { id, status } => {
                acp::SessionUpdate::ToolCallUpdate(acp::ToolCallUpdate::new(
                    acp::ToolCallId::new(id.as_str()),
                    acp::ToolCallUpdateFields::new().status(match status {
                        ToolStatus::InProgress => acp::ToolCallStatus::InProgress,
                        ToolStatus::Completed => acp::ToolCallStatus::Completed,
                        ToolStatus::Failed => acp::ToolCallStatus::Failed,
                    }),
                ))
            }
            Self::Plan { entries } => acp::SessionUpdate::Plan(acp::Plan::new(
                entries
                    .iter()
                    .map(|entry| {
                        acp::PlanEntry::new(
                            &entry.content,
                            acp::PlanEntryPriority::Medium,
                            match entry.status {
                                PortableTodoStatus::Pending => acp::PlanEntryStatus::Pending,
                                PortableTodoStatus::InProgress => acp::PlanEntryStatus::InProgress,
                                PortableTodoStatus::Completed => acp::PlanEntryStatus::Completed,
                            },
                        )
                    })
                    .collect(),
            )),
        }
    }
}

fn text_chunk(chunk: &acp::ContentChunk) -> Option<String> {
    match &chunk.content {
        acp::ContentBlock::Text(text) => Some(text.text.clone()),
        _ => None,
    }
}

#[derive(Clone)]
struct HistoryEntry {
    event: HistoryEvent,
    bytes: usize,
    can_cut_after: bool,
}

#[derive(Clone, Default)]
pub struct History {
    events: VecDeque<HistoryEntry>,
    bytes: usize,
    max_bytes: Option<usize>,
    max_events: Option<usize>,
    calls: HashMap<String, bool>,
    discarding: bool,
}

impl History {
    pub fn new(limits: ControlledLimits) -> Self {
        Self {
            max_bytes: limits.history_max_bytes,
            max_events: limits.history_max_events,
            ..Self::default()
        }
    }

    pub fn import(events: Vec<HistoryEvent>, limits: ControlledLimits) -> anyhow::Result<Self> {
        let mut history = Self::new(limits);
        for event in events {
            history.push(event)?;
        }
        history.ensure_complete()?;
        Ok(history)
    }

    pub fn ensure_complete(&self) -> anyhow::Result<()> {
        anyhow::ensure!(self.calls.is_empty(), "unfinished replay tool call");
        Ok(())
    }

    pub fn push(&mut self, event: HistoryEvent) -> anyhow::Result<()> {
        // Count each event plus its separator. A nonempty array uses one
        // fewer separator than events.
        let size = usize::MAX - remaining_size(&event, usize::MAX)? + 1;
        let bytes = self
            .bytes
            .checked_add(size)
            .ok_or_else(|| anyhow::anyhow!("session history limit reached"))?;
        anyhow::ensure!(
            self.max_events.is_none_or(|max| self.events.len() < max)
                && self.max_bytes.is_none_or(|max| bytes <= max),
            "session history limit reached",
        );
        match &event {
            HistoryEvent::ToolCall { id, title, .. } => {
                anyhow::ensure!(
                    !id.is_empty() && id.len() <= 256 && !title.is_empty() && title.len() <= 128,
                    "invalid replay tool call"
                );
                anyhow::ensure!(!self.calls.contains_key(id), "duplicate replay tool call");
                self.calls.insert(id.clone(), false);
            }
            HistoryEvent::ToolStatus {
                id,
                status: ToolStatus::InProgress,
            } => {
                let running = self
                    .calls
                    .get_mut(id)
                    .ok_or_else(|| anyhow::anyhow!("unpaired replay tool update"))?;
                anyhow::ensure!(!*running, "duplicate replay tool progress");
                *running = true;
            }
            HistoryEvent::ToolStatus { id, .. } => {
                anyhow::ensure!(
                    self.calls.remove(id).is_some(),
                    "unpaired replay tool update"
                );
            }
            HistoryEvent::User { .. } => self.ensure_complete()?,
            HistoryEvent::Plan { entries } => anyhow::ensure!(
                entries.len() <= 256
                    && entries.iter().all(|entry| !entry.content.trim().is_empty()),
                "invalid replay plan"
            ),
            _ => (),
        }
        let can_cut_after = self.calls.is_empty();
        if self.discarding {
            // Keep validating updates for an evicted tool call until it closes.
            self.discarding = !can_cut_after;
            return Ok(());
        }
        self.bytes = bytes;
        self.events.push_back(HistoryEntry {
            event,
            bytes: size,
            can_cut_after,
        });
        if self.uses_portable_budget() {
            let (first, bytes) = self.fitting_suffix(STATE_BYTES - b"[]".len());
            self.events.drain(..first);
            self.bytes = bytes;
            self.discarding = self.events.is_empty() && !can_cut_after;
        }
        Ok(())
    }

    fn uses_portable_budget(&self) -> bool {
        self.max_bytes.is_none() && self.max_events.is_none()
    }

    fn fitting_suffix(&self, budget: usize) -> (usize, usize) {
        let mut bytes = self.bytes;
        if bytes.saturating_sub(1) <= budget {
            return (0, bytes);
        }
        for (index, entry) in self.events.iter().enumerate() {
            bytes -= entry.bytes;
            if entry.can_cut_after && bytes.saturating_sub(1) <= budget {
                return (index + 1, bytes);
            }
        }
        (self.events.len(), 0)
    }

    fn json_from(&self, first: usize) -> serde_json::Result<Value> {
        serde_json::to_value(
            self.events
                .iter()
                .skip(first)
                .map(|entry| &entry.event)
                .collect::<Vec<_>>(),
        )
    }

    pub fn as_json(&self) -> anyhow::Result<Value> {
        Ok(self.json_from(0)?)
    }

    pub fn logical_messages(&self) -> Vec<String> {
        // Adjacent user chunks have no message boundary in replay.
        // Assistant text and reasoning append independently between user runs and tool calls.
        self.events
            .iter()
            .map(|entry| &entry.event)
            .collect::<Vec<_>>()
            .chunk_by(|left, right| {
                let left_is_user = matches!(left, HistoryEvent::User { .. });
                let right_is_user = matches!(right, HistoryEvent::User { .. });
                left_is_user == right_is_user && !matches!(right, HistoryEvent::ToolCall { .. })
            })
            .flat_map(|events| {
                let mut text = String::new();
                let mut thought = String::new();
                for event in events {
                    match event {
                        HistoryEvent::User { text: delta }
                        | HistoryEvent::Assistant { text: delta } => text.push_str(delta),
                        HistoryEvent::Thought { text: delta } => thought.push_str(delta),
                        _ => (),
                    }
                }
                [text, thought]
            })
            .filter(|text| !text.is_empty())
            .collect()
    }

    pub fn updates(&self) -> impl Iterator<Item = acp::SessionUpdate> + '_ {
        self.events.iter().map(|entry| entry.event.replay())
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/endside/acp/state_test.rs"]
mod tests;
