//! Queue ownership switches from the live actor to disk under the live registry lock.
use super::{AgentError, AgentManager, Command, QueueItem, Shared, load_queue, lock, save_queue};
use dgc_protocol::{
    chunk_text,
    event::EventKind,
    ids::{AgentId, MessageId},
    model::{Agent, AgentState, SendBehavior},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::VecDeque;

#[derive(Deserialize)]
pub(super) struct Request {
    id: AgentId,
    #[serde(flatten)]
    action: Action,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Action {
    List {
        #[serde(default)]
        offset: usize,
    },
    Show {
        message: MessageId,
    },
    Cancel {
        message: MessageId,
    },
    Preview,
    Release,
}

impl QueueItem {
    pub(super) fn new(text: String, behavior: SendBehavior) -> Self {
        Self {
            id: Some(MessageId::generate()),
            held: false,
            text,
            behavior,
        }
    }
}

impl AgentManager {
    pub(super) async fn queue_control(&self, request: Request) -> Result<Value, AgentError> {
        let Request { id, action } = request;
        let sender = {
            let live = lock(&self.shared.live);
            if let Some(entry) = live.get(&id) {
                entry.sender.clone()
            } else {
                let agent = self.load(&id)?;
                if !matches!(agent.state, AgentState::Stopped | AgentState::Failed) {
                    return Err(AgentError::state(agent.state));
                }
                let path = self.shared.queue_path(&id);
                let mut queue = if matches!(action, Action::Preview) {
                    super::read_queue(&path)?
                } else {
                    load_queue(&path)?
                };
                return apply(&self.shared, &agent, &mut queue, action);
            }
        };
        Self::request_via(
            sender,
            |reply| Command::Queue { action, reply },
            || self.not_live(&id),
        )
        .await
    }
}

pub(super) fn apply(
    shared: &Shared,
    agent: &Agent,
    queue: &mut VecDeque<QueueItem>,
    action: Action,
) -> Result<Value, AgentError> {
    let held = queue.front().is_some_and(|i| i.held);
    let count = queue.len();
    match action {
        Action::Preview => Ok(
            json!({"dry_run":true,"agent_id":agent.id,"workspace_id":agent.workspace_id,
            "provider":agent.provider,"state":agent.state,"has_session":agent.provider_session_id.is_some(),"auto_approve":agent.auto_approve,
            "queued":count,"held":held}),
        ),
        Action::List { offset } => {
            let items = queue
                .iter()
                .skip(offset)
                .take(256)
                .map(|item| json!({"id":item.id,"bytes":item.text.len(),"behavior":item.behavior}))
                .collect::<Vec<_>>();
            let next = offset.saturating_add(items.len());
            Ok(json!({"count":count,"held":held,"items":items,"next":(next<count).then_some(next)}))
        }
        Action::Show { message } => {
            let item = queue
                .iter()
                .find(|i| i.id.as_ref() == Some(&message))
                .ok_or(AgentError::NotFound("message"))?;
            let end = item.text.floor_char_boundary(64 * 1024);
            Ok(json!({"id":message,"text":item.text[..end],"truncated":end<item.text.len()}))
        }
        Action::Cancel { message } => {
            let index = queue
                .iter()
                .position(|i| i.id.as_ref() == Some(&message))
                .ok_or(AgentError::NotFound("message"))?;
            let item = queue.remove(index).ok_or(AgentError::NotFound("message"))?;
            if let Err(err) = save_queue(&shared.queue_path(&agent.id), queue) {
                queue.insert(index, item);
                return Err(err);
            }
            for text in chunk_text(&item.text) {
                shared.emit_or_warn(
                    &agent.id,
                    EventKind::QueueDiscarded {
                        text,
                        behavior: item.behavior,
                    },
                );
            }
            Ok(json!({"cancelled":message,"remaining":queue.len()}))
        }
        Action::Release => Err(AgentError::state(agent.state)),
    }
}
