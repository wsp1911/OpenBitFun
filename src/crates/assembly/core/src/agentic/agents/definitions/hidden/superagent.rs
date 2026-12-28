//! Hidden session roles selected only by a device instance.
use crate::agentic::agents::{
    standard_harness_tools, standard_harness_user_context_policy, Agent, UserContextPolicy,
};
use crate::agentic::session::SystemPromptCacheIdentity;
use crate::superagent::protocol_specs as specs;
use sha2::{Digest, Sha256};
pub(crate) const MAIN: &str = "SuperAgentMain";
pub(crate) const WORKER: &str = "SuperAgentWorker";

pub(crate) fn is_role(name: &str) -> bool {
    matches!(name, MAIN | WORKER)
}

#[derive(Clone, Copy)]
pub(crate) struct Role {
    pub(crate) worker: bool,
}
pub(crate) fn roles() -> [Role; 2] {
    [Role { worker: false }, Role { worker: true }]
}

impl Role {
    // The provider sees the role catalog regardless of who sent this turn.
    // Actual calls are checked separately against the turn's authority.
    pub(crate) fn catalog(self, has_source: bool) -> Vec<String> {
        let mut names = self.default_tools();
        if !has_source {
            names.retain(|name| name != "SourceRead");
        }
        names
    }

    pub(crate) fn conversation_tools(self) -> Vec<String> {
        if self.worker {
            self.workspace_tools(true)
        } else {
            vec!["OrchestratorTasks".into(), "OrchestratorRequest".into()]
        }
    }

    fn workspace_tools(self, can_work: bool) -> Vec<String> {
        let mut tools = standard_harness_tools();
        tools.retain(|s| {
            self.worker
                && (matches!(
                    s.as_str(),
                    "Read" | "view_image" | "Grep" | "Glob" | "GetFileDiff"
                ) || can_work
                    && matches!(
                        s.as_str(),
                        "Write"
                            | "Edit"
                            | "Delete"
                            | "ExecCommand"
                            | "ExecControl"
                            | "WriteStdin"
                            | "WebSearch"
                            | "WebFetch"
                            | "FindSkill"
                            | "Skill"
                            | "AgentSpawn"
                            | "AgentControl"
                            | "AgentList"
                            | "AgentWait"
                            | "AgentSendInput"
                            | "ListModels"
                    ))
        });
        tools
    }

    pub(crate) fn allowed(self, can_work: bool) -> Vec<String> {
        let mut tools = self.workspace_tools(can_work);
        tools.extend(specs(self.worker).into_iter().map(|t| t.name.to_owned()));
        tools.push("SourceRead".into());
        if self.worker {
            tools.push("AssignmentAck".into());
        } else {
            tools.extend(["OrchestratorRead".into(), "OrchestratorManage".into()]);
        }
        tools
    }
}
#[async_trait::async_trait]
impl Agent for Role {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn id(&self) -> &str {
        if self.worker {
            WORKER
        } else {
            MAIN
        }
    }
    fn name(&self) -> &str {
        if self.worker {
            "SuperAgent Worker"
        } else {
            "SuperAgent"
        }
    }
    fn description(&self) -> &str {
        if self.worker {
            "Execute a device assignment in its task workspace"
        } else {
            "Coordinate requests and worker reports on this device"
        }
    }
    fn prompt_template_name(&self, _: Option<&str>) -> &str {
        if self.worker {
            "superagent_worker"
        } else {
            "superagent_main"
        }
    }
    fn system_prompt_cache_identity(&self, model: Option<&str>) -> SystemPromptCacheIdentity {
        // Refresh on template edits, never on message source changes.
        let name = self.prompt_template_name(model);
        let template = crate::agentic::agents::get_embedded_prompt(name).unwrap_or_default();
        SystemPromptCacheIdentity::new(format!("template:{name}:{:x}", Sha256::digest(template)))
    }
    fn default_tools(&self) -> Vec<String> {
        let mut tools = self.allowed(true);
        if !self.worker {
            tools.push("OrchestratorRequest".into());
        }
        tools
    }
    fn include_dynamic_mcp_tools(&self) -> bool {
        false
    }
    fn user_context_policy(&self) -> UserContextPolicy {
        if self.worker {
            standard_harness_user_context_policy()
        } else {
            UserContextPolicy::empty().with_workspace_context()
        }
    }
    fn is_readonly(&self) -> bool {
        false
    }
}
