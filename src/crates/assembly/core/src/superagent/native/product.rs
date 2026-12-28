//! Device sessions use the product coordinator. The engine remains the sole
//! owner of the assignment and lease. Session metadata is never a credential.
use super::*;
use crate::agentic::tools::implementations::exec_command::CommandEnvironmentBinding;
use crate::agentic::{
    agents::{
        superagent::{is_role, roles, Role},
        Agent,
    },
    coordination::{
        get_global_coordinator, get_global_scheduler, ConversationCoordinator,
        DialogSubmissionPolicy, DialogTriggerSource,
    },
    core::SessionConfig,
    tools::framework::{PermissionIntent, Tool as ProductTool, ToolResult, ToolUseContext},
};
use crate::util::errors::{OpenBitFunError, OpenBitFunResult};
use openbitfun_agent_tools::ToolRestrictionError;
use openbitfun_runtime_ports::{
    AgentDialogTurnPort, AgentDialogTurnRequest, AgentTurnSettlementRequest,
    AgentTurnSettlementStatus, PermissionMode, SessionStoragePathRequest,
};
use std::sync::LazyLock;

pub(crate) const CREATOR: &str = "device-superagent";

/// Extend only the registry of a runtime hosting a device instance. Do not
/// change the baseline tool packs for other delivery profiles.
pub(in crate::superagent) async fn install_protocol_tools() -> Result<()> {
    static INSTALLED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
    INSTALLED
        .get_or_try_init(|| async {
            let registry = crate::agentic::tools::registry::get_global_tool_registry();
            let mut registry = registry.write().await;
            let protocol = tools();
            for tool in &protocol {
                ensure!(
                    registry.get_tool(tool.name()).is_none(),
                    "Conflicting device tool {}",
                    tool.name()
                );
            }
            for tool in protocol {
                registry.register_tool_without_external_source_notification(tool);
            }
            Ok::<(), anyhow::Error>(())
        })
        .await?;
    Ok(())
}

pub(in crate::superagent) mod conversation;
mod coordination;
struct ProtocolTool {
    name: &'static str,
    description: &'static str,
    schema: Value,
    role: Option<Role>,
}
fn tools() -> Vec<Arc<dyn ProductTool>> {
    let mut tools: Vec<Arc<dyn ProductTool>> = vec![Arc::new(ProtocolTool {
        name: "SourceRead",
        description: "Read a fresh discussion page for a current delivery. No URLs or credentials.",
        schema: schemars::schema_for!(source::ReadPage).to_value(),
        role: None,
    })];
    tools.push(Arc::new(ProtocolTool {
        name: "OrchestratorRequest",
        description: "Forward the current direct user message unchanged for task evaluation. Only for explicit requests to dispatch or manage work. Never for conversation, questions or status.",
        schema: serde_json::json!({"type":"object","properties":{},"additionalProperties":false}),
        role: Some(Role { worker: false }),
    }));
    tools.extend(coordination::extra_tools());
    for role in roles() {
        for t in specs(role.worker) {
            let mut schema = t.parameters.to_value();
            schema["type"] = "object".into();
            coordination::extend_schema(t.name, &mut schema);
            if t.name == "AssignmentReport" {
                schema["properties"]["pr_number"] = serde_json::json!({
                    "type":"integer", "minimum":1,
                    "description":"Actual GitHub PR number from the current checkout. The host verifies author, repository and HEAD before linking it."
                });
                schema["properties"]["pr_repository"] = serde_json::json!({
                    "type":"string",
                    "description":"GitHub owner/repo for pr_number. Required when multiple repositories are checked out."
                });
            }
            tools.push(Arc::new(ProtocolTool {
                name: t.name,
                description: t.description,
                schema,
                role: Some(role),
            }));
        }
    }
    tools
}

struct Active {
    id: Identity,
    tools: Vec<String>,
    admitted: bool,
    github: Option<WorkerGitHub>,
    token: CancellationToken,
}
impl Active {
    fn role(&self) -> Role {
        Role {
            worker: matches!(self.id.authority, Authority::Worker(_)),
        }
    }
}
static ACTIVE: LazyLock<Mutex<HashMap<String, Active>>> = LazyLock::new(Default::default);
struct Registration(String);
impl Registration {
    fn bind(
        id: Identity,
        can_work: bool,
        token: CancellationToken,
        github: Option<WorkerGitHub>,
    ) -> Result<Self> {
        let role = Role {
            worker: matches!(id.authority, Authority::Worker(_)),
        };
        let tools = role.allowed(can_work);
        let mut map = ACTIVE
            .lock()
            .map_err(|_| anyhow!("device sessions unavailable"))?;
        let session = id.session.clone();
        ensure!(!map.contains_key(&session), "device session already active");
        map.insert(
            session.clone(),
            Active {
                id,
                tools,
                admitted: false,
                github,
                token,
            },
        );
        Ok(Self(session))
    }
}
impl Drop for Registration {
    fn drop(&mut self) {
        if let Ok(mut map) = ACTIVE.lock() {
            map.remove(&self.0);
        }
    }
}
pub(in crate::superagent) fn running(session: &str) -> bool {
    ACTIVE.lock().is_ok_and(|map| map.contains_key(session))
        || get_global_scheduler().is_some_and(|s| s.is_session_busy_or_queued(session))
}

pub(crate) fn restrict_turn(
    session: &str,
    creator: Option<&str>,
    stored: &str,
    requested: &str,
    turn: Option<&str>,
    source: DialogTriggerSource,
) -> OpenBitFunResult<Option<Vec<String>>> {
    if creator != Some(CREATOR) && !is_role(stored) && !is_role(requested) {
        return Ok(None);
    }
    let denied = || {
        OpenBitFunError::Validation(
            "Submit SuperAgent messages through the owning device instance".into(),
        )
    };
    let mut map = ACTIVE.lock().map_err(|_| denied())?;
    let active = map.get_mut(session).ok_or_else(denied)?;
    if creator != Some(CREATOR)
        || stored != requested
        || requested != active.role().id()
        || active.admitted
        || active.token.is_cancelled()
        || source != DialogTriggerSource::AgentSession
        || turn.is_none()
        || active.id.turn.get().map(String::as_str) != turn
    {
        return Err(denied());
    }
    active.admitted = true;
    Ok(Some(
        active
            .role()
            .catalog(active.id.host.0.io.has_source_reader()),
    ))
}

// Use the effective tool name after deferred-tool resolution. An advertised
// tool never grants a run, and an engine turn queued behind chat cannot lend
// its authority to the foreground turn.
pub(crate) fn preflight_tool(
    session: &str,
    turn: &str,
    agent: &str,
    name: &str,
) -> Result<(), ToolRestrictionError> {
    if !is_role(agent) {
        return Ok(());
    }
    let denied = |message: &str| ToolRestrictionError::Denied {
        tool_name: name.into(),
        message: Some(message.into()),
    };
    if let Some(access) = conversation::access(session, turn) {
        if access.role.id() != agent || !access.tools.iter().any(|t| t == name) {
            return Err(denied("This tool is unavailable in direct conversation."));
        }
        if access.owner.strong_count() == 0 {
            return Err(denied("SuperAgent offline"));
        }
        return Ok(());
    }
    let map = ACTIVE
        .lock()
        .map_err(|_| denied("SuperAgent unavailable"))?;
    let a = map
        .get(session)
        .filter(|a| {
            a.admitted
                && !a.token.is_cancelled()
                && a.role().id() == agent
                && a.id.turn.get().is_some_and(|t| t == turn)
        })
        .ok_or_else(|| denied("Inactive SuperAgent turn"))?;
    if !a.tools.iter().any(|t| t == name) {
        return Err(denied(
            "This tool is unavailable in the current engine turn.",
        ));
    }
    Ok(())
}

// Recheck the durable grant once at actual dispatch, after permission waits.
// Never hold a registry lock across a store read.
pub(crate) fn check_tool(
    session: &str,
    turn: &str,
    agent: &str,
    name: &str,
) -> Result<(), ToolRestrictionError> {
    preflight_tool(session, turn, agent, name)?;
    if agent == crate::agentic::agents::superagent::WORKER {
        let current = conversation::owner(session).and_then(|(host, assignment)| {
            let assignment = assignment.context("missing worker assignment")?;
            let engine = host.engine()?;
            engine.check_assignment(&assignment, session)?;
            Ok(())
        });
        current.map_err(|_| ToolRestrictionError::Denied {
            tool_name: name.into(),
            message: Some("Worker assignment no longer active".into()),
        })?;
    }
    Ok(())
}

// Cards and explicit context reads must describe the same grants, binding and
// pending question. Only the active lease or run can supply these fields.
fn enrich_context(id: &Identity, github: Option<&WorkerGitHub>, result: &mut Value) -> Result<()> {
    let engine = id.host.engine()?;
    match &id.authority {
        Authority::Worker(run) => {
            result["github"] = serde_json::to_value(github)?;
            result["pending_question"] = serde_json::to_value(engine.pending_question(run)?)?;
        }
        Authority::Main(key) => {
            result["github_account"] = serde_json::to_value(id.host.0.io.github_account())?;
            result["human_action"] = serde_json::to_value(engine.review_question(key, now())?)?;
            result["can_manage"] = engine
                .owner_request(key, coordination::OWNER, now())
                .is_ok()
                .into();
        }
        _ => anyhow::bail!("expected a session role"),
    }
    Ok(())
}

impl ProtocolTool {
    fn accepts(&self, agent: &str) -> bool {
        is_role(agent) && self.role.is_none_or(|r| r.id() == agent)
    }
    async fn invoke(&self, input: &Value, ctx: &ToolUseContext) -> Result<Value> {
        let session = ctx.session_id.as_deref().context("missing session")?;
        let turn = ctx.dialog_turn_id.as_deref().context("missing turn")?;
        let call = ctx
            .tool_call_id
            .as_deref()
            .filter(|v| !v.is_empty())
            .context("missing call")?;
        if ctx.agent_type.as_deref() == Some(Role { worker: false }.id()) {
            if let Some(value) = conversation::invoke(session, turn, self.name, input).await? {
                return Ok(value);
            }
        }
        let (id, github) = {
            let map = ACTIVE
                .lock()
                .map_err(|_| anyhow!("device sessions unavailable"))?;
            let a = map.get(session).context("inactive device session")?;
            ensure!(
                a.admitted
                    && !a.token.is_cancelled()
                    && self.accepts(a.role().id())
                    && ctx.agent_type.as_deref() == Some(a.role().id())
                    && a.id.turn.get().is_some_and(|t| t == turn),
                "inactive tool invocation"
            );
            (a.id.clone(), a.github.clone())
        };
        if self.name == "SourceRead" {
            let args: source::ReadPage = serde_json::from_value(input.clone())?;
            return id
                .read(&args.delivery, args.page)
                .await?
                .context("no readable discussion for this delivery");
        }
        let request = serde_json::to_string(&("tool", session, turn, call))?;
        if self.name == "OrchestratorRead" {
            return coordination::read(&id, serde_json::from_value(input.clone())?).await;
        }
        let mut args = input.clone();
        if let Some((authority, command)) = coordination::command(&id, self.name, &mut args)? {
            return coordination::handle(&id, authority, command, &request);
        }
        let mut linked = None;
        let mut route = engine::ReportRoute::default();
        if self.name == "AssignmentReport" {
            route = coordination::report_route(&mut args)?;
            let repository = args
                .as_object_mut()
                .and_then(|o| o.remove("pr_repository"))
                .filter(|v| !v.is_null());
            ensure!(
                repository.is_none() || args["pr_number"].is_u64(),
                "pr_repository requires pr_number"
            );
            if let Some(number) = args
                .as_object_mut()
                .and_then(|o| o.remove("pr_number"))
                .filter(|v| !v.is_null())
            {
                let number = number
                    .as_u64()
                    .filter(|n| *n > 0)
                    .context("invalid PR number")?;
                let Authority::Worker(run) = &id.authority else {
                    anyhow::bail!("worker required")
                };
                let binding = github
                    .as_ref()
                    .context("instance GitHub identity required")?;
                ensure!(
                    !id.host.engine()?.worker_context(run)?.report_only(),
                    "cannot link a PR on a report-only turn"
                );
                let mut report: engine::Report = serde_json::from_value(args)?;
                ensure!(!report.summary.trim().is_empty(), "report summary required");
                let url = id
                    .host
                    .0
                    .io
                    .link_worker_pr(
                        &id.host,
                        run,
                        binding,
                        number,
                        repository
                            .as_ref()
                            .map(|v| v.as_str().context("invalid pr_repository"))
                            .transpose()?,
                    )
                    .await?;
                if !report.evidence.contains(&url) {
                    report.evidence.push(url.clone());
                }
                linked = Some(url);
                args = serde_json::to_value(report)?;
            }
        }
        let mut result = if self.name == "AssignmentReport" {
            coordination::handle(
                &id,
                id.authority.clone(),
                Command::ReportTo {
                    report: serde_json::from_value(args)?,
                    route,
                },
                &request,
            )?
        } else {
            id.invoke(self.name, args, request)?
        };
        if let Some(url) = linked {
            return Ok(serde_json::json!({"report":result,"verified_pr":url}));
        }
        if matches!(self.name, "AssignmentContext" | "OrchestratorContext") {
            enrich_context(&id, github.as_ref(), &mut result)?;
            id.with_sources(result).await
        } else {
            Ok(result)
        }
    }
}
#[async_trait::async_trait]
impl ProductTool for ProtocolTool {
    fn name(&self) -> &str {
        self.name
    }
    async fn description(&self) -> OpenBitFunResult<String> {
        Ok(self.short_description())
    }
    fn short_description(&self) -> String {
        self.description.into()
    }
    fn input_schema(&self) -> Value {
        self.schema.clone()
    }
    async fn is_available_in_context(&self, ctx: Option<&ToolUseContext>) -> bool {
        ctx.and_then(|c| c.agent_type.as_deref())
            .is_some_and(|a| self.accepts(a))
    }
    fn permission_intents(
        &self,
        _: &Value,
        _: &ToolUseContext,
    ) -> OpenBitFunResult<Vec<PermissionIntent>> {
        // The engine authenticates and authorizes protocol calls. All standard
        // tools retain their own product permission evaluation.
        Ok(vec![])
    }
    async fn call_impl(
        &self,
        input: &Value,
        ctx: &ToolUseContext,
    ) -> OpenBitFunResult<Vec<ToolResult>> {
        let data = self
            .invoke(input, ctx)
            .await
            .map_err(|e| OpenBitFunError::Validation(e.to_string()))?;
        Ok(vec![ToolResult::Result {
            result_for_assistant: Some(data.to_string()),
            data,
            image_attachments: None,
        }])
    }
}

fn coordinator() -> Result<Arc<ConversationCoordinator>> {
    get_global_coordinator().context("SuperAgent requires the product conversation coordinator")
}
pub(in crate::superagent) async fn create(
    workspace: &Path,
    model: &str,
    worker: bool,
    name: &str,
    session: Option<String>,
) -> Result<String> {
    let workspace_service = crate::service::workspace::get_global_workspace_service()
        .context("Workspace service unavailable")?;
    let record = workspace_service
        .register_local_workspace_record(workspace.to_owned())
        .await?;
    let config = SessionConfig {
        workspace_id: Some(record.id),
        model_id: Some(model.to_owned()),
        permission_mode: Some(PermissionMode::FullAccess),
        ..Default::default()
    };
    Ok(coordinator()?
        .create_session_with_workspace_and_creator(
            session,
            name.into(),
            Role { worker }.id().into(),
            config,
            workspace.to_string_lossy().into_owned(),
            Some(CREATOR.into()),
        )
        .await?
        .session_id)
}
async fn restore(l: &Launch) -> Result<Arc<ConversationCoordinator>> {
    let co = coordinator()?;
    let manager = co.get_session_manager();
    let session = match manager.get_session(&l.session) {
        Some(s) => s,
        None => {
            co.restore_session_for_workspace(
                SessionStoragePathRequest {
                    workspace_path: l.workspace.clone(),
                    remote_connection_id: None,
                    remote_ssh_host: None,
                },
                &l.session,
            )
            .await?
        }
    };
    let role = Role {
        worker: l.run.is_some(),
    };
    ensure!(
        session.agent_type == role.id()
            && session.created_by.as_deref() == Some(CREATOR)
            && session.config.workspace_path.as_deref().map(Path::new)
                == Some(l.workspace.as_path())
            && session.config.remote_connection_id.is_none()
            && session.config.remote_ssh_host.is_none(),
        "device session binding mismatch"
    );
    Ok(co)
}

async fn wait(co: &ConversationCoordinator, l: &Launch, timeout: u64) -> Result<Option<bool>> {
    use openbitfun_runtime_ports::PortErrorKind;
    match crate::product_runtime::wait_for_coordinated_turn(
        co,
        AgentTurnSettlementRequest {
            session_id: l.session.clone(),
            turn_id: l.turn.clone(),
            wait_timeout_ms: timeout,
        },
    )
    .await
    {
        Ok(r) => Ok(Some(r.status == AgentTurnSettlementStatus::Completed)),
        Err(e) if e.kind == PortErrorKind::Timeout => Ok(None),
        // A queued turn removed before admission settles without a transcript.
        // No model or assignment tool could have run. Never infer failure for
        // an admitted turn whose authoritative result is missing.
        Err(e)
            if e.kind == PortErrorKind::OutcomeUnknown
                && ACTIVE.lock().is_ok_and(|map| {
                    map.get(&l.session)
                        .is_some_and(|a| !a.admitted && a.id.turn.get() == Some(&l.turn))
                }) =>
        {
            Ok(Some(false))
        }
        Err(e) => anyhow::bail!("{}", e.message),
    }
}
pub(in crate::superagent) async fn terminal(l: &Launch) -> Result<Option<bool>> {
    let co = restore(l).await?;
    let manager = co.get_session_manager();
    let _mutation = manager.acquire_session_mutation(&l.session).await?;
    let turns = manager
        .load_persisted_transcript_turns_locked(&l.session)
        .await?;
    use openbitfun_services_core::session::TurnStatus;
    Ok(turns
        .as_deref()
        .unwrap_or_default()
        .iter()
        .find(|t| t.turn_id == l.turn)
        .and_then(|t| match t.status {
            TurnStatus::Completed => Some(true),
            TurnStatus::Error | TurnStatus::Cancelled => Some(false),
            TurnStatus::InProgress => None,
        }))
}
fn dialog_request(
    session: &str,
    workspace: &Path,
    role: Role,
    turn: String,
    message: String,
    original_message: Option<String>,
    source: DialogTriggerSource,
) -> AgentDialogTurnRequest {
    AgentDialogTurnRequest {
        session_id: session.to_owned(),
        message,
        original_message,
        turn_id: Some(turn),
        agent_type: role.id().into(),
        workspace_path: Some(workspace.to_string_lossy().into_owned()),
        workspace_id: None,
        remote_connection_id: None,
        remote_ssh_host: None,
        policy: DialogSubmissionPolicy::for_source(source),
        output_schema: None,
        execution: Default::default(),
        reply_route: None,
        prepended_reminders: vec![],
        attachments: vec![],
        metadata: Default::default(),
    }
}

impl InstanceHost {
    async fn bind_worker_shell(
        &self,
        assignment: &engine::Assignment,
        path: &Path,
        session: &str,
        turn: &str,
    ) -> Result<(Option<WorkerGitHub>, CommandEnvironmentBinding)> {
        let shell = self
            .0
            .io
            .worker_shell(self, assignment, path)
            .await?
            .context("Worker shell environment unavailable")?;
        Ok((shell.github, shell.environment.bind(session, turn)?))
    }

    /// IPC observers have no local session stream. Resolve the workspace
    /// from the owner's receipt and let turn admission validate it again.
    pub async fn chat(&self, session: &str, id: String, text: String) -> Result<()> {
        ensure!(
            !id.trim().is_empty()
                && id.len() <= 128
                && !text.trim().is_empty()
                && text.len() <= 65536,
            "invalid chat input"
        );
        let (owner, assignment) = conversation::owner(session)?;
        ensure!(
            Arc::ptr_eq(&owner.0, &self.0) && self.uses_product_sessions(),
            "wrong session owner"
        );
        let role = Role {
            worker: assignment.is_some(),
        };
        let workspace = if let Some(a) = assignment {
            self.verified_workspace(&a).await?.1
        } else {
            self.main_workspace()
        };
        let scheduler = get_global_scheduler().context("session owner unavailable")?;
        scheduler
            .submit_dialog_turn(dialog_request(
                session,
                &workspace,
                role,
                id,
                text,
                None,
                DialogTriggerSource::DesktopUi,
            ))
            .await
            .map_err(|e| anyhow!(e.message))?;
        Ok(())
    }

    pub(super) async fn product_turn(
        &self,
        c: &Claim,
        token: CancellationToken,
        id: Identity,
        l: Launch,
        model: &str,
        can_work: bool,
        mut context: Value,
    ) -> Result<()> {
        let co = restore(&l).await?;
        let scheduler =
            get_global_scheduler().context("SuperAgent requires the dialog scheduler")?;
        // Reconcile previously persisted Ask sessions only after verifying
        // the instance, workspace and role. Ordinary sessions are unaffected.
        let manager = co.get_session_manager();
        if manager.session_permission_mode(&l.session) != Some(PermissionMode::FullAccess) {
            manager
                .update_session_permission_mode(&l.session, Some(PermissionMode::FullAccess))
                .await?;
        }
        if manager
            .get_session(&l.session)
            .and_then(|s| s.config.model_id)
            .as_deref()
            != Some(model)
        {
            co.update_session_model(&l.session, model).await?;
        }
        if !self.can_start(c)? {
            return Ok(());
        }
        let original = match &c.effect {
            Effect::WakeMain(_) => match self.engine()?.main_context(&c.lease, now())? {
                engine::MainTask::Evaluate { requests, .. } => requests
                    .into_iter()
                    .map(|r| format!("[{}] {}", r.actor, r.text))
                    .collect::<Vec<_>>()
                    .join("\n"),
                engine::MainTask::Review { ticket, .. } => format!(
                    "[Worker #{}] {}",
                    ticket.assignment.ticket,
                    ticket.report.map(|r| r.summary).unwrap_or(ticket.objective)
                ),
            },
            Effect::SubmitInputs { context, run } => {
                let inputs = context
                    .inputs
                    .iter()
                    .filter(|i| i.seq > 1)
                    .map(|i| format!("[{}] {}", i.actor, i.text))
                    .collect::<Vec<_>>();
                let mut text = format!("[SuperAgent #{}]", run.assignment.ticket);
                if context.inputs.first().is_some_and(|i| i.seq == 1) || inputs.is_empty() {
                    text.push_str(&format!(" {}", context.mandate.goal.objective));
                }
                if !inputs.is_empty() {
                    text.push_str(&format!("\n{}", inputs.join("\n")));
                }
                text
            }
            _ => unreachable!(),
        };
        id.turn
            .set(l.turn.clone())
            .map_err(|_| anyhow!("duplicate turn binding"))?;
        let (github, _environment) = match &l.run {
            Some(run) if can_work => {
                let (github, guard) = self
                    .bind_worker_shell(&run.assignment, &l.workspace, &l.session, &l.turn)
                    .await?;
                (github, Some(guard))
            }
            _ => (None, None),
        };
        let registration = Registration::bind(id.clone(), can_work, token.clone(), github.clone())?;
        JsonFileStore
            .write_atomic_strict(&self.launch_path(l.operation), &l)
            .await?;
        if l.run.is_some() {
            self.observe(c, Outcome::Started)?;
        }
        if token.is_cancelled() {
            drop(registration);
            return self.complete_turn(c, &l, false);
        }
        if let Err(error) = enrich_context(&id, github.as_ref(), &mut context) {
            warn!("Cannot prepare SuperAgent turn for {}: {error}", l.session);
            drop(registration);
            return self.complete_turn(c, &l, false);
        }
        let role = Role {
            worker: l.run.is_some(),
        };
        // Use the same session operation lock and queue as desktop sends.
        // The port registers settlement even when a personal turn is still running.
        if let Err(error) = scheduler
            .submit_dialog_turn(dialog_request(
                &l.session,
                &l.workspace,
                role,
                l.turn.clone(),
                source::card(context, role.worker),
                Some(original),
                DialogTriggerSource::AgentSession,
            ))
            .await
        {
            warn!(
                "Device turn submission failed for {}: {}",
                l.session, error.message
            );
            drop(registration);
            return self.complete_turn(c, &l, false);
        }
        let mut cancelling = false;
        let success = loop {
            tokio::select! {
                _ = token.cancelled(), if !cancelling => {
                    cancelling = true;
                    if let Err(error) = scheduler.cancel_queued_or_active_turn(&l.session, &l.turn).await {
                        warn!("Device turn cancellation failed for {}: {error}", l.session);
                    }
                }
                outcome = wait(&co, &l, 60_000) => {
                    if let Some(done) = outcome? { break done; }
                }
            }
        };
        drop(registration);
        self.complete_turn(c, &l, success)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agentic::agents::superagent::{MAIN, WORKER};
    use crate::agentic::{agents::AgentRegistry, tools::registry::ToolRegistry};

    #[test]
    fn hidden_roles_use_standard_registration_and_prompts() {
        let agents = AgentRegistry::new();
        let mut registry = ToolRegistry::new();
        for tool in tools() {
            registry.register_tool_without_external_source_notification(tool);
        }
        for role in roles() {
            let id = role.id();
            assert!(agents.get_mode_agent(id).is_none());
            assert!(agents
                .resolve_primary_agent_for_turn(id, None, true, None)
                .is_some());
            let agent = agents.get_agent(id, None).unwrap();
            let name = agent.prompt_template_name(None);
            let prompt = crate::agentic::agents::get_embedded_prompt(name).unwrap();
            assert!(prompt.contains(if role.worker {
                "AssignmentContext"
            } else {
                "OrchestratorContext"
            }));
            let identity = agent.system_prompt_cache_identity(None);
            assert_ne!(identity.scope_key, format!("template:{name}"));
            assert_eq!(
                identity.scope_key,
                agent.system_prompt_cache_identity(Some("other")).scope_key
            );
            for tool in agent.default_tools() {
                // The minimal test build has no optional Git, web or image packs.
                if matches!(
                    tool.as_str(),
                    "WebFetch" | "WebSearch" | "GetFileDiff" | "view_image"
                ) {
                    continue;
                }
                assert!(
                    registry.get_tool(&tool).is_some(),
                    "missing {id} tool {tool}"
                );
            }
        }
    }

    #[test]
    fn worker_tools_match_in_chat_and_work_but_not_status_or_main() {
        let [main, worker] = roles();
        let full = worker.default_tools();
        for command in [
            "ExecCommand",
            "WriteStdin",
            "ExecControl",
            "Edit",
            "Write",
            "Delete",
            "Skill",
            "AgentSpawn",
        ] {
            assert!(full.iter().any(|t| t == command));
            assert!(worker.conversation_tools().iter().any(|t| t == command));
            for restricted in [worker.allowed(false), main.default_tools()] {
                assert!(!restricted.iter().any(|t| t == command));
            }
        }
        assert!(worker.allowed(false).iter().any(|t| t == "Read"));
        assert!(!full.iter().any(|t| matches!(
            t.as_str(),
            "OrchestratorDecide" | "RunTests" | "SearchFiles" | "ListFiles" | "SessionControl"
        )));
        assert!(!main.default_tools().iter().any(|t| t == "AssignmentReport"));
    }

    #[test]
    fn a_known_role_or_creator_does_not_authorize_an_unbound_turn() {
        for (creator, stored, requested) in [
            (None, "Standard", WORKER),
            (Some(CREATOR), MAIN, "Standard"),
            (Some(CREATOR), WORKER, WORKER),
            (Some(CREATOR), MAIN, MAIN),
        ] {
            assert!(restrict_turn(
                "unbound",
                creator,
                stored,
                requested,
                Some("fake"),
                DialogTriggerSource::AgentSession
            )
            .is_err());
        }
        assert!(restrict_turn(
            "ordinary",
            None,
            "Standard",
            "Standard",
            None,
            DialogTriggerSource::DesktopApi
        )
        .unwrap()
        .is_none());
    }
}
