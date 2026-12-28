use super::recovery::Launch;
use super::*;
use engine::roles;
use openbitfun_agent::{
    AgentBuilder, ModelMessage, ModelStream, PermissionReply, Tool, ToolContext, ToolDefinition,
    TurnEvent, TurnOutcome,
};
use openbitfun_services_core::workspace_writer::WorkspaceWriter;
use serde_json::Value;
use std::{collections::BTreeMap, sync::OnceLock};

pub(super) mod product;
mod source;
mod workspace_tools;
struct Provider {
    model: Arc<dyn ModelProvider>,
    worker: bool,
    admitted: CancellationToken,
}

pub(crate) fn specs(worker: bool) -> Vec<roles::Tool> {
    if worker {
        roles::worker_tools()
    } else {
        roles::main_tools()
    }
}

#[async_trait::async_trait]
impl ModelProvider for Provider {
    fn model_id(&self) -> &str {
        self.model.model_id()
    }
    fn stream_idle_timeout(&self) -> Option<Duration> {
        self.model.stream_idle_timeout()
    }
    async fn stream(
        &self,
        messages: Vec<ModelMessage>,
        mut tools: Vec<ToolDefinition>,
    ) -> Result<ModelStream> {
        self.admitted.cancelled().await;
        // The embedded runtime includes Read by default. Omit it for Main and
        // independently reject any attempted use at the permission boundary.
        if !self.worker {
            tools.retain(|tool| tool.name != "Read");
        }
        let specs = specs(self.worker);
        for tool in &mut tools {
            if let Some(spec) = specs.iter().find(|s| s.name == tool.name) {
                tool.parameters = serde_json::to_value(&spec.parameters)?;
                tool.parameters["type"] = "object".into();
            } else {
                ensure!(
                    tool.name == "SourceRead"
                        || self.worker
                            && matches!(
                                tool.name.as_str(),
                                "Read" | "Write" | "ListFiles" | "SearchFiles" | "RunTests"
                            ),
                    "unexpected native tool"
                );
            }
        }
        self.model.stream(messages, tools).await
    }
}

pub(super) async fn create_session(
    product_model: Option<&str>,
    worker: bool,
    root: &Path,
    workspace: &Path,
    model: Arc<dyn ModelProvider>,
    name: &str,
) -> Result<String> {
    if let Some(model) = product_model {
        return product::create(workspace, model, worker, name, None).await;
    }
    let agent = AgentBuilder::from_provider(Provider {
        model,
        worker: false,
        admitted: CancellationToken::new(),
    })
    .open(workspace, root)?;
    let session = agent.create_session(name).await?;
    Ok(session.id().to_owned())
}

/// Never derive authority from metadata, tool inputs or user text.
#[derive(Clone)]
struct Identity {
    host: InstanceHost,
    session: String,
    turn: Arc<OnceLock<String>>,
    authority: Authority,
}
impl Identity {
    fn validate(&self, ctx: &ToolContext) -> Result<()> {
        ensure!(
            ctx.session_id == self.session
                && self.turn.get() == Some(&ctx.turn_id)
                && !ctx.cancellation.is_cancelled(),
            "inactive tool invocation"
        );
        Ok(())
    }
    fn call(&self, name: &str, args: Value, ctx: ToolContext) -> Result<Value> {
        self.validate(&ctx)?;
        let request = serde_json::to_string(&(
            "tool",
            ctx.session_id,
            ctx.turn_id,
            ctx.round_id,
            ctx.tool_call_id,
        ))?;
        self.invoke(name, args, request)
    }
    fn invoke(&self, name: &str, args: Value, request: String) -> Result<Value> {
        let result = roles::call(
            &mut *self.host.engine()?,
            self.authority.clone(),
            &request,
            name,
            args,
            now(),
        )?;
        self.host.0.notify.notify_one();
        Ok(result)
    }
    async fn permit(&self, req: &PermissionRequest) -> bool {
        if req.session_id != self.session {
            return false;
        }
        let name = req.source.identity.as_str();
        let worker = matches!(self.authority, Authority::Worker(_));
        if name == "SourceRead" && req.action == name && self.host.0.io.has_source_reader() {
            return true;
        }
        if specs(worker)
            .iter()
            .any(|s| s.name == name && req.action == name)
        {
            // Only the internal role protocol. Every invocation still goes
            // through the engine's identity, schema, grant and lease checks.
            return true;
        }
        let Authority::Worker(run) = &self.authority else {
            return false;
        };
        if !matches!(
            (name, req.action.as_str()),
            ("Read", "read")
                | ("Write", "Write")
                | ("ListFiles", "ListFiles")
                | ("SearchFiles", "SearchFiles")
                | ("RunTests", "RunTests")
        ) {
            return false;
        }
        let allowed = || {
            self.host.engine().is_ok_and(|e| {
                e.worker_context(run).is_ok_and(|ctx| {
                    matches!(name, "Read" | "ListFiles" | "SearchFiles") || !ctx.report_only()
                })
            })
        };
        if !allowed() {
            return false;
        }
        let approved = if name == "RunTests" {
            self.host.0.io.approve_tests(run, req).await
        } else {
            self.host.0.io.approve_file(run, req).await
        };
        approved && allowed()
    }
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct Write {
    file_path: String,
    content: String,
}

impl InstanceHost {
    fn role_agent(
        &self,
        id: &Identity,
        workspace: &Path,
        can_work: bool,
        admitted: CancellationToken,
    ) -> Result<openbitfun_agent::Agent> {
        let worker = matches!(id.authority, Authority::Worker(_));
        let mut builder = AgentBuilder::from_provider(Provider {
            model: if worker {
                self.0.worker_model.clone()
            } else {
                self.0.model.clone()
            },
            worker,
            admitted,
        })
        .instructions(source::instructions(worker, self.0.io.has_source_reader()));
        if self.0.io.has_source_reader() {
            builder = builder.tool(id.reader()?)?;
        }
        for spec in specs(worker) {
            let name = spec.name;
            let role = id.clone();
            builder = builder.tool(Tool::new(
                name,
                spec.description,
                move |args: BTreeMap<String, Value>, ctx| {
                    let role = role.clone();
                    async move {
                        let result = role.call(name, serde_json::to_value(args)?, ctx)?;
                        if matches!(name, "OrchestratorContext" | "AssignmentContext") {
                            role.with_sources(result).await
                        } else {
                            Ok(result)
                        }
                    }
                },
            )?)?;
        }
        if worker {
            builder = workspace_tools::register(builder, id, workspace, can_work)?;
        }
        if can_work {
            let identity = id.clone();
            let writer = Arc::new(WorkspaceWriter::open(workspace)?);
            builder = builder.tool(Tool::new(
                "Write",
                "Write a complete UTF-8 file relative to this workspace after approval.",
                move |args: Write, ctx| {
                    let id = identity.clone();
                    let writer = writer.clone();
                    async move {
                        id.validate(&ctx)?;
                        let Authority::Worker(run) = &id.authority else {
                            anyhow::bail!("worker required")
                        };
                        let context = id.host.engine()?.worker_context(run)?;
                        ensure!(!context.report_only(), "report-only turn");
                        ensure!(
                            !args
                                .file_path
                                .split(['/', '\\'])
                                .any(|p| p.eq_ignore_ascii_case(".git")),
                            "Git metadata is protected"
                        );
                        // Do not detach a blocking write across cancellation. The
                        // runtime settles this callback before releasing its slot.
                        writer.replace(Path::new(&args.file_path), args.content.as_bytes())?;
                        Ok(serde_json::json!({"written":args.file_path}))
                    }
                },
            )?)?;
        }
        builder.open(workspace, &self.0.root)
    }

    pub(super) async fn native_turn(&self, c: &Claim, token: CancellationToken) -> Result<()> {
        let (workspace, session, authority, run, through, can_work) = match &c.effect {
            Effect::WakeMain(_) => (
                self.main_workspace(),
                self.main_session().to_owned(),
                Authority::Main(c.lease.clone()),
                None,
                0,
                false,
            ),
            Effect::SubmitInputs { run, context } => {
                ensure!(
                    run.instance == self.instance_id() && run.assignment.project == context.project,
                    "worker target mismatch"
                );
                self.check_target(&run.assignment)?;
                let (res, path) = self
                    .resources(&run.assignment)
                    .await?
                    .context("missing worker")?;
                ensure!(res.session == run.session, "worker binding mismatch");
                (
                    path,
                    run.session.clone(),
                    Authority::Worker(run.clone()),
                    Some(run.clone()),
                    context.inputs.last().context("empty submission")?.seq,
                    !context.report_only(),
                )
            }
            _ => unreachable!(),
        };
        let id = Identity {
            host: self.clone(),
            session: session.clone(),
            turn: Arc::default(),
            authority,
        };
        let Some(context) = self.wake_context(c).await? else {
            return Ok(());
        };
        if let Some(model) = self.0.io.product_model(run.is_some()) {
            let launch = Launch {
                version: 2,
                operation: c.lease.effect,
                workspace,
                session,
                turn: uuid::Uuid::new_v4().to_string(),
                run,
                through,
            };
            return Box::pin(self.product_turn(c, token, id, launch, model, can_work, context))
                .await;
        }
        let admitted = CancellationToken::new();
        let agent = self.role_agent(&id, &workspace, can_work, admitted.clone())?;
        let native = agent.restore_session(&session).await?;
        ensure!(
            native.tool_recovery().await?.is_none(),
            "pending native tool recovery"
        );
        if !self.can_start(c)? {
            return Ok(());
        }
        let prompt = source::card(context, run.is_some());
        let mut handle = native.start_turn(prompt, token.clone()).await;
        let turn = handle.id().to_owned();
        id.turn
            .set(turn.clone())
            .map_err(|_| anyhow!("duplicate turn binding"))?;
        let launch = Launch {
            version: 1,
            operation: c.lease.effect,
            workspace,
            session,
            turn,
            run,
            through,
        };
        JsonFileStore
            .write_atomic_strict(&self.launch_path(c.lease.effect), &launch)
            .await?;
        if let Some(run) = &launch.run {
            self.observe(c, Outcome::Started)?;
            if self.engine()?.worker_context(run).is_err() {
                token.cancel();
            }
        }
        let mut observer = self
            .0
            .io
            .observe_turn(&launch.session, &launch.turn, &c.effect);
        admitted.cancel();
        while let Some(event) = handle.next_event().await {
            if let Some(observer) = &mut observer {
                observer.event(&event);
            }
            let requests = match event {
                TurnEvent::PermissionRequested(req) => vec![req],
                TurnEvent::Lagged { .. } => handle.pending_permissions().await,
                _ => continue,
            };
            for req in requests {
                let allow = tokio::select! {
                    biased;
                    _=token.cancelled()=>break,
                    result=id.permit(&req)=>result,
                };
                let reply = if allow {
                    PermissionReply::Once
                } else {
                    PermissionReply::Reject {
                        feedback: Some("Not authorized for this assignment".into()),
                    }
                };
                if let Err(e) = handle.reply(&req.request_id, reply).await {
                    if !token.is_cancelled() {
                        return Err(e);
                    }
                }
            }
        }
        let result = handle.wait().await;
        // Finish can immediately schedule the next turn on the same session.
        drop(native);
        drop(agent);
        ensure!(
            result.session_id == launch.session && result.turn_id == launch.turn,
            "settlement mismatch"
        );
        let success = match result.outcome {
            TurnOutcome::Completed(_) => true,
            TurnOutcome::Cancelled | TurnOutcome::Failed(_) => false,
            _ => anyhow::bail!("native turn requires reconciliation: {}", launch.turn),
        };
        self.complete_turn(c, &launch, success)
    }
    fn complete_turn(&self, c: &Claim, launch: &Launch, success: bool) -> Result<()> {
        if launch.run.is_some() {
            self.finish(launch, success)
        } else if self.engine()?.main_context(&c.lease, now()).is_ok() {
            self.observe(
                c,
                Outcome::Failed {
                    reason: "Main turn ended without a decision".into(),
                },
            )
        } else {
            Ok(())
        }
    }
}
