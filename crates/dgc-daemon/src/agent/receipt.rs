//! Reserve before any effect. A missing final write must never cause a resend.
use super::{AgentError, CreateOptions, LaunchSource, runs::Runs};
use crate::handlers::{agent_for_response, encode};
use dgc_protocol::{
    ids::{AgentId, MessageId, TurnId},
    methods::{AgentCreateParams, AgentSendParams},
    model::SendOutcome,
    rpc::{INVALID_PARAMS, INVALID_STATE, NOT_FOUND, RpcError},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

#[derive(Serialize, Deserialize)]
#[serde(tag = "operation", content = "input", rename_all = "snake_case")]
enum Input {
    Run(AgentCreateParams),
    Send(AgentSendParams),
}
#[derive(Deserialize)]
pub(super) struct Submit {
    key: String,
    #[serde(flatten)]
    input: Input,
}
#[derive(Deserialize)]
pub(super) struct Lookup {
    key: String,
}

pub(super) struct Sent {
    pub outcome: SendOutcome,
    pub message_id: Option<MessageId>,
    pub turn_id: Option<TurnId>,
}
#[derive(Serialize, Deserialize)]
struct Record {
    fingerprint: String,
    operation: String,
    agent_id: AgentId,
    turn_id: Option<TurnId>,
    message_id: Option<MessageId>,
    outcome: Option<SendOutcome>,
    status: String,
    created_at: String,
}
fn key_hash(key: &str) -> Result<String, RpcError> {
    if key.trim().is_empty() || key.len() > 256 {
        return Err(RpcError::new(
            INVALID_PARAMS,
            "request ID must contain 1..256 bytes",
        ));
    }
    Ok(format!("{:x}", Sha256::digest(key.as_bytes())))
}
fn unavailable(_: crate::store::StoreError) -> RpcError {
    RpcError::new(INVALID_STATE, "receipt unavailable; check before retrying")
}

type Gate = tokio::sync::Mutex<()>;
pub(super) type Locks = std::sync::Mutex<std::collections::HashMap<String, std::sync::Weak<Gate>>>;

impl Runs {
    pub(super) fn receipt_show(&self, Lookup { key }: Lookup) -> Result<Value, RpcError> {
        let r: Record = self
            .agents
            .shared
            .store
            .receipt(&key_hash(&key)?)
            .map_err(unavailable)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "receipt not found"))?;
        let mut value = encode(&r)?;
        if let Value::Object(ref mut obj) = value {
            obj.remove("fingerprint");
        }
        Ok(value)
    }
    fn replay_receipt(&self, r: Record) -> Result<Value, RpcError> {
        match r.status.as_str() {
            "accepted" if r.operation == "run" => {
                encode(&agent_for_response(self.agents.get(&r.agent_id)?))
            }
            "accepted" => {
                Ok(json!({"outcome":r.outcome,"message_id":r.message_id,"turn_id":r.turn_id}))
            }
            "rejected" => Err(RpcError::new(
                INVALID_STATE,
                "previous request was rejected; use a new request ID",
            )),
            _ => Err(RpcError::new(
                INVALID_STATE,
                "request outcome unknown; inspect receipt before proceeding",
            )),
        }
    }
    pub(super) async fn submit(&self, Submit { key, input }: Submit) -> Result<Value, RpcError> {
        let hash = key_hash(&key)?;
        let fingerprint = format!(
            "{:x}",
            Sha256::digest(
                serde_json::to_vec(&input)
                    .map_err(|_| RpcError::new(INVALID_PARAMS, "invalid request"))?
            )
        );
        let store = &self.agents.shared.store;
        let gate = {
            let mut locks = super::lock(&self.receipts);
            locks.retain(|_, gate| gate.strong_count() > 0);
            let slot = locks.entry(hash.clone()).or_default();
            slot.upgrade().unwrap_or_else(|| {
                let gate = std::sync::Arc::<Gate>::default();
                *slot = std::sync::Arc::downgrade(&gate);
                gate
            })
        };
        let _guard = gate.lock().await;
        if let Some(r) = store.receipt::<Record>(&hash).map_err(unavailable)? {
            if r.fingerprint != fingerprint {
                return Err(RpcError::new(
                    INVALID_PARAMS,
                    "request ID already used with different inputs",
                ));
            }
            return self.replay_receipt(r);
        }
        let (operation, agent_id, turn_id) = match &input {
            Input::Run(_) => ("run", AgentId::generate(), Some(TurnId::generate())),
            Input::Send(s) => ("send", s.agent_id.clone(), None),
        };
        let mut record = Record {
            fingerprint,
            operation: operation.into(),
            agent_id,
            turn_id,
            message_id: None,
            outcome: None,
            status: "unknown".into(),
            created_at: crate::time::now_rfc3339(),
        };
        store.save_receipt(&hash, &record).map_err(unavailable)?;
        let result = match input {
            Input::Run(params) => {
                let gate = self.agents.workspace_start_gate(&params.workspace_id);
                let _starts = gate.lock.read().await;
                match self.agents.active_workspace(&params.workspace_id) {
                    Err(e) => Err(e),
                    Ok(ws) => {
                        self.agents
                            .create_in_workspace(
                                params,
                                CreateOptions::default(),
                                ws,
                                Some(LaunchSource::Receipt(
                                    &record.agent_id,
                                    record.turn_id.as_ref().ok_or_else(|| {
                                        RpcError::new(INVALID_STATE, "missing turn")
                                    })?,
                                )),
                                None,
                                None,
                            )
                            .await
                            .map(|_| ())
                    }
                }
            }
            Input::Send(params) => self.agents.send_detail(params).await.map(|sent| {
                record.outcome = Some(sent.outcome);
                record.message_id = sent.message_id;
                record.turn_id = sent.turn_id;
            }),
        };
        record.status = match &result {
            Ok(()) => "accepted",
            Err(AgentError::Provider(_) | AgentError::Storage(_)) => "unknown",
            Err(_) => "rejected",
        }
        .into();
        store.save_receipt(&hash, &record).map_err(unavailable)?;
        result?;
        self.replay_receipt(record)
    }
}

#[tokio::test]
async fn m12_actor_lost_after_delivery_is_uncertain() {
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let actor = tokio::spawn(async move {
        drop(rx.recv().await);
    });
    let result = super::AgentManager::request_via(
        tx,
        |reply| super::Command::Send {
            text: "test".into(),
            behavior: dgc_protocol::model::SendBehavior::Queue,
            only_idle: false,
            reply,
        },
        || AgentError::NotFound("agent"),
    )
    .await;
    actor.await.unwrap();
    assert!(matches!(result, Err(AgentError::Provider(_))));
}
