//! A desktop conversation borrows neither a delivery lease nor a worker run.
//! Bindings come from the live host's receipts, never from client metadata.
use super::*;
use std::sync::Weak;

#[derive(Clone)]
struct Binding {
    owner: Weak<Inner>,
    assignment: Option<engine::Assignment>,
}
static SESSIONS: LazyLock<Mutex<HashMap<String, Binding>>> = LazyLock::new(Default::default);

pub(in crate::superagent) fn bind(
    host: &InstanceHost,
    session: &str,
    assignment: Option<engine::Assignment>,
) -> Result<()> {
    let mut sessions = SESSIONS
        .lock()
        .map_err(|_| anyhow!("session catalog unavailable"))?;
    sessions.retain(|_, b| b.owner.strong_count() != 0);
    if let Some(previous) = sessions.get(session) {
        ensure!(
            previous.owner.ptr_eq(&Arc::downgrade(&host.0)) && previous.assignment == assignment,
            "duplicate SuperAgent session binding"
        );
        return Ok(());
    }
    sessions.insert(
        session.to_owned(),
        Binding {
            owner: Arc::downgrade(&host.0),
            assignment,
        },
    );
    Ok(())
}

pub(in crate::superagent) fn restore_bindings(host: &InstanceHost) -> Result<()> {
    bind(host, host.main_session(), None)?;
    for t in host.snapshot()?.tickets {
        if let Some(res) = host
            .attempts(t.assignment.ticket)?
            .into_iter()
            .find(|a| a.assignment == t.assignment)
            .and_then(|a| a.resources)
        {
            bind(host, &res.session, Some(t.assignment))?;
        }
    }
    Ok(())
}

pub(super) fn owner(session: &str) -> Result<(InstanceHost, Option<engine::Assignment>)> {
    let b = SESSIONS
        .lock()
        .map_err(|_| anyhow!("session catalog unavailable"))?
        .get(session)
        .cloned()
        .context("SuperAgent session unavailable on this host")?;
    Ok((
        InstanceHost(b.owner.upgrade().context("SuperAgent offline")?),
        b.assignment,
    ))
}

// Direct turns carry an active assignment or a main-session message. Neither
// grants permission to consume deliveries, mutate tickets or submit reports.
type Key = (String, String);
pub(super) struct Access {
    pub(super) owner: Weak<Inner>,
    pub(super) role: Role,
    pub(super) tools: Vec<String>,
    text: Option<String>,
}
static DIRECT: LazyLock<Mutex<HashMap<Key, Arc<Access>>>> = LazyLock::new(Default::default);
pub(super) fn access(session: &str, turn: &str) -> Option<Arc<Access>> {
    DIRECT
        .lock()
        .ok()?
        .get(&(session.to_owned(), turn.to_owned()))
        .cloned()
}

pub(crate) struct DirectTurn {
    key: Key,
    pub(crate) catalog: Vec<String>,
    pub(crate) reminder: String,
    _environment: Option<CommandEnvironmentBinding>,
}
impl Drop for DirectTurn {
    fn drop(&mut self) {
        if let Ok(mut turns) = DIRECT.lock() {
            turns.remove(&self.key);
        }
    }
}

pub(crate) async fn admit(
    session: &str,
    stored: &str,
    workspace: Option<&str>,
    turn: Option<&str>,
    message: &str,
) -> Result<DirectTurn> {
    let (host, assignment) = owner(session)?;
    let role = Role {
        worker: assignment.is_some(),
    };
    ensure!(role.id() == stored, "SuperAgent role mismatch");
    let path = Path::new(workspace.context("missing workspace")?);
    let key = (
        session.to_owned(),
        turn.filter(|t| !t.is_empty())
            .context("missing turn")?
            .to_owned(),
    );
    let mut environment = None;
    let reminder = if let Some(a) = &assignment {
        let (resources, root) = host.verified_workspace(a).await?;
        ensure!(
            resources.session == session && root == path,
            "inactive worker binding"
        );
        host.engine()?.check_assignment(a, session)?;
        let (github, guard) = host.bind_worker_shell(a, &root, session, &key.1).await?;
        // The assignment can be revoked while preparing the command environment.
        host.engine()?.check_assignment(a, session)?;
        environment = Some(guard);
        format!(
            "Direct conversation with the owner. Answer here. Instance context: {}. \
             Only perform work requested in this message. No active run for this turn. \
             Do not call Assignment tools or SourceRead, submit reports or answer a pending ticket.",
            serde_json::json!({"github": github}),
        )
    } else {
        ensure!(
            session == host.main_session() && path == host.main_workspace(),
            "inactive main session"
        );
        format!("Instance GitHub account for Workers: {}. Direct conversation. Reply to the person here. Use OrchestratorTasks for status. Only when this message explicitly requests dispatch or task management, call OrchestratorRequest once to forward this exact message for evaluation. Do not promise dispatch before it is confirmed.", host.0.io.github_account().as_deref().unwrap_or("none"))
    };
    let access = Access {
        owner: Arc::downgrade(&host.0),
        role,
        tools: role.conversation_tools(),
        text: (!role.worker).then(|| message.to_owned()),
    };
    let mut turns = DIRECT
        .lock()
        .map_err(|_| anyhow!("conversation unavailable"))?;
    ensure!(!turns.contains_key(&key), "duplicate conversation turn");
    turns.insert(key.clone(), Arc::new(access));
    Ok(DirectTurn {
        key,
        catalog: role.catalog(host.0.io.has_source_reader()),
        reminder,
        _environment: environment,
    })
}

pub(in crate::superagent) async fn invoke(
    session: &str,
    turn: &str,
    tool: &str,
    input: &Value,
) -> Result<Option<Value>> {
    let Some(message) = access(session, turn) else {
        return Ok(None);
    };
    let host = InstanceHost(message.owner.upgrade().context("SuperAgent offline")?);
    ensure!(host.main_session() == session, "main session required");
    ensure!(
        input.as_object().is_some_and(|o| o.is_empty()),
        "expected empty arguments"
    );
    match tool {
        "OrchestratorTasks" => {
            let mut snapshot = host.snapshot()?;
            let policy = &snapshot.policy;
            snapshot
                .tickets
                .retain(|t| policy.grant(&t.assignment.project).is_some());
            Ok(Some(serde_json::to_value(snapshot.tickets)?))
        }
        "OrchestratorRequest" => {
            host.0
                .io
                .request_evaluation(
                    &host,
                    turn,
                    message.text.clone().context("main session required")?,
                )
                .await?;
            Ok(Some(serde_json::json!({"accepted_for_evaluation":true})))
        }
        _ => anyhow::bail!("no active orchestration lease"),
    }
}
