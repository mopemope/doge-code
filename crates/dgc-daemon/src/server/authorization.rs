use dgc_protocol::ids::{AgentId, WorkspaceId};
use dgc_protocol::methods::{AgentIdParams, RpcMethod};
use dgc_protocol::model::AgentState;
use dgc_protocol::rpc::{FORBIDDEN, INVALID_PARAMS, RpcError};
use serde::Deserialize;
use serde_json::Value;

use crate::agent::AgentManager;
use crate::peer::ConnectionContext;

enum Access {
    Read,
    Descendant,
    User,
}

impl From<RpcMethod> for Access {
    fn from(method: RpcMethod) -> Self {
        use RpcMethod::*;

        match method {
            Hello | DaemonStatus | ProjectList | WorkspaceList | ProfileList | AgentList
            | AgentGet | AgentEvents | ScheduleList | ScheduleGet | ScheduleNext | ScriptLogs
            | PermissionList | PermissionGet | Subscribe | Unsubscribe => Self::Read,
            AgentCreate | AgentSend | AgentInterrupt | AgentArchive => Self::Descendant,
            ReviewStatus
            | ReviewNote
            | TurnList
            | RunCompare
            | ScheduleUpdate
            | AgentChild
            | RunCapacity
            | Receipt
            | ReceiptShow
            | Integrations
            | IntegrationCheck
            | Workflow
            | Delivery
            | RunIntegrate
            | ReviewDiff
            | ReviewRequest
            | ReviewShow
            | ReviewVerify
            | ReviewSend
            | RunStart
            | RunRetention
            | RunList
            | RunStop
            | RunRetry
            | DaemonShutdown
            | DaemonDrain
            | WorkspaceArchivePreview
            | ProjectAdd
            | ProjectRemove
            | WorkspaceCreate
            | WorkspaceArchive
            | AgentHandoff
            | AgentPurge
            | AgentQueue
            | AgentResume
            | ScheduleCreate
            | SchedulePause
            | ScheduleResume
            | ScheduleRun
            | ScheduleRemove
            | ScriptList
            | ScriptTrust
            | ScriptStart
            | ScriptStop
            | PermissionRespond => Self::User,
        }
    }
}

impl ConnectionContext {
    pub(super) fn permits(&self, method: RpcMethod) -> bool {
        match Access::from(method) {
            Access::Read => true,
            Access::Descendant => !matches!(self, Self::Restricted),
            Access::User => matches!(self, Self::User),
        }
    }

    pub(super) fn authorize(
        &self,
        method: Option<RpcMethod>,
        params: &Value,
        agents: &AgentManager,
    ) -> Result<(), RpcError> {
        if matches!(self, Self::User) {
            return Ok(());
        }
        let Some(method) = method.filter(|method| self.permits(*method)) else {
            return Err(forbidden("not allowed from a supervised agent's process"));
        };
        if let Self::Agent(caller) = self
            && matches!(Access::from(method), Access::Descendant)
        {
            let agent = agents
                .get(caller)
                .ok()
                .filter(|agent| {
                    // A connection keeps its classification after the
                    // caller's provider exits; a stopped caller has no rights.
                    agent.mcp
                        && !matches!(
                            agent.state,
                            AgentState::Archived | AgentState::Stopped | AgentState::Failed
                        )
                })
                .ok_or_else(|| {
                    forbidden("scoped agent operations require a live MCP-enabled caller")
                })?;
            match method {
                RpcMethod::AgentCreate => {
                    let scope = CreateScope::deserialize(params).map_err(invalid_scope)?;
                    if scope.parent_id.as_ref() != Some(caller) || scope.profile.is_some() {
                        return Err(forbidden(
                            "agent creation requires the calling agent as parent and no profile",
                        ));
                    }
                    if agent.workspace_id != scope.workspace_id {
                        return Err(forbidden(
                            "agent creation requires the calling agent's workspace",
                        ));
                    }
                }
                RpcMethod::AgentSend => {
                    let scope = SendScope::deserialize(params).map_err(invalid_scope)?;
                    check_descendant(agents, caller, &scope.agent_id)?;
                }
                RpcMethod::AgentInterrupt | RpcMethod::AgentArchive => {
                    let scope = AgentIdParams::deserialize(params).map_err(invalid_scope)?;
                    check_descendant(agents, caller, &scope.id)?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub(super) fn kind(&self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Agent(_) => "agent",
            Self::Restricted => "restricted",
        }
    }

    pub(super) fn agent_id(&self) -> Option<&AgentId> {
        match self {
            Self::Agent(id) => Some(id),
            _ => None,
        }
    }
}

// Read the same identifiers as the handler without decoding or copying its
// prompt and other payload.
#[derive(Deserialize)]
struct CreateScope {
    workspace_id: WorkspaceId,
    parent_id: Option<AgentId>,
    profile: Option<String>,
}

#[derive(Deserialize)]
struct SendScope {
    agent_id: AgentId,
}

fn invalid_scope(_: serde_json::Error) -> RpcError {
    RpcError::new(INVALID_PARAMS, "invalid agent params")
}

fn forbidden(message: &'static str) -> RpcError {
    RpcError::new(FORBIDDEN, message)
}

fn check_descendant(
    agents: &AgentManager,
    caller: &AgentId,
    target: &AgentId,
) -> Result<(), RpcError> {
    if agents.is_strict_descendant(caller, target) {
        Ok(())
    } else {
        Err(forbidden("target is not a descendant of the calling agent"))
    }
}
