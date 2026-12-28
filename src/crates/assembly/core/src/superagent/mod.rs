//! Embedded, device-local agent instance. Only the owning host may supply authenticated
//! inputs, operator actions and file permissions. No public command surface.
use crate::runtime_ownership::CoreRuntimeOwnership;
use anyhow::{anyhow, ensure, Context, Result};
use engine::{
    Authority, Claim, Command, Effect, Engine, Id, Mode, Outcome, Policy, Receipt, Run, Snapshot,
};
use log::warn;
use openbitfun_agent::{CancellationToken, ModelProvider, PermissionRequest};
use openbitfun_services_core::json_store::JsonFileStore;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    fs::File,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
pub use superagent_engine as engine;
use superagent_sqlite::SqliteStore;
use tokio::{sync::Notify, task::JoinSet};

pub use crate::agentic::tools::implementations::exec_command::LocalCommandEnvironment;

pub struct WorkerShell {
    pub environment: LocalCommandEnvironment,
    /// Host-issued, non-secret information for AssignmentContext.
    pub github: Option<WorkerGitHub>,
}

#[derive(Clone, Serialize)]
pub struct WorkerGitHub {
    /// Source hints, independent of the authenticated instance identity.
    pub repository: Option<String>,
    pub account: String,
    pub branch: String,
    pub base: Option<String>,
}

mod native;
pub(crate) use native::{
    product::{
        check_tool, conversation::admit as admit_conversation, preflight_tool, restrict_turn,
        CREATOR,
    },
    specs as protocol_specs,
};
mod recovery;
#[cfg(test)]
mod tests;
mod workspace;

/// Optional observation of an admitted native turn. Dropped on every exit,
/// including cancellation. Observers never acquire a writer or decide permissions.
pub trait TurnObserver: Send + Sync {
    fn event(&mut self, event: &openbitfun_agent::TurnEvent);
}

/// Trusted application callbacks. An inspection must never send a message.
/// The host keeps external receipts keyed by instance and effect ID.
#[async_trait::async_trait]
pub trait InstanceIo: Send + Sync {
    fn work_root(&self) -> Option<&Path> {
        None
    }

    /// A managed product host selects models by configuration key. Standalone
    /// hosts supplying raw SDK providers have no product coordinator.
    fn product_model(&self, _worker: bool) -> Option<&str> {
        None
    }
    /// Forward an explicit work request from the direct main session.
    async fn request_evaluation(
        &self,
        _host: &InstanceHost,
        _turn: &str,
        _text: String,
    ) -> Result<()> {
        anyhow::bail!("Direct task requests unavailable")
    }
    async fn transcript_page(
        &self,
        _instance: &str,
        _attempt: &engine::Attempt,
        _before: Option<usize>,
    ) -> Result<serde_json::Value> {
        anyhow::bail!("Worker history unavailable")
    }
    /// Public login only. Main never receives shell credentials.
    fn github_account(&self) -> Option<String> {
        None
    }
    async fn worker_shell(
        &self,
        _host: &InstanceHost,
        _assignment: &engine::Assignment,
        _path: &Path,
    ) -> Result<Option<WorkerShell>> {
        Ok(None)
    }
    async fn link_worker_pr(
        &self,
        _host: &InstanceHost,
        _run: &Run,
        _binding: &WorkerGitHub,
        _number: u64,
        _repository: Option<&str>,
    ) -> Result<String> {
        anyhow::bail!("GitHub association unavailable")
    }
    /// Read-only source pages for admitted deliveries. The host resolves all
    /// addresses, credentials and bindings. A missing page is normal for local input.
    fn has_source_reader(&self) -> bool {
        false
    }
    async fn source_page(
        &self,
        _delivery: &str,
        _page: Option<u32>,
        _refresh: bool,
    ) -> Result<Option<serde_json::Value>> {
        Ok(None)
    }
    fn observe_turn(
        &self,
        _session: &str,
        _turn: &str,
        _effect: &Effect,
    ) -> Option<Box<dyn TurnObserver>> {
        None
    }
    /// Running repository code requires a separate, explicit approval.
    /// A host's file policy can never authorize process execution.
    async fn approve_tests(&self, _run: &Run, _request: &PermissionRequest) -> bool {
        false
    }
    async fn approve_file(&self, _run: &Run, _request: &PermissionRequest) -> bool {
        false
    }
    async fn reply(&self, claim: &Claim) -> Outcome;
}

#[derive(Clone)]
pub struct InstanceHost(Arc<Inner>);
type Coordinator = Engine<SqliteStore>;

struct Inner {
    _lock: File,
    ownership: CoreRuntimeOwnership,
    root: PathBuf,
    binding: Binding,
    configured_project: Option<String>,
    engine: Mutex<Coordinator>,
    model: Arc<dyn ModelProvider>,
    worker_model: Arc<dyn ModelProvider>,
    io: Arc<dyn InstanceIo>,
    notify: Notify,
    active: Mutex<HashMap<Id, CancellationToken>>,
    main: tokio::sync::Mutex<()>,
    driver: tokio::sync::Mutex<()>,
}

#[derive(Serialize, Deserialize)]
struct Binding {
    version: u32,
    instance: String,
    // Retain historical resource identities for inspection and cancellation.
    // Only the current policy grants execution authority.
    repositories: BTreeMap<String, PathBuf>,
    main_session: String,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
const LEASE_MS: u64 = 600_000;

impl InstanceHost {
    /// Resolve a previously approved product model through the existing factory.
    /// Configuration changes require fresh approval from the owning application.
    pub async fn open_configured(
        root: &Path,
        instance: &str,
        repositories: &BTreeMap<String, PathBuf>,
        policy: Policy,
        model_id: &str,
        fingerprint: &str,
        io: Arc<dyn InstanceIo>,
    ) -> Result<Self> {
        let factory = crate::infrastructure::ai::get_global_ai_client_factory().await?;
        let model = factory
            .get_client_by_approved_binding(model_id, fingerprint)
            .await?;
        Self::open_local(root, instance, repositories, policy, model, io).await
    }

    /// Use a private data directory outside all checkouts. One exclusive driver
    /// per instance root. Sessions additionally take their native writer locks.
    pub async fn open_local(
        root: &Path,
        instance: &str,
        repositories: &BTreeMap<String, PathBuf>,
        policy: Policy,
        model: Arc<dyn ModelProvider>,
        io: Arc<dyn InstanceIo>,
    ) -> Result<Self> {
        Self::open_with_models(
            root,
            instance,
            repositories,
            policy,
            model.clone(),
            model,
            io,
        )
        .await
    }
    pub async fn open_with_models(
        root: &Path,
        instance: &str,
        repositories: &BTreeMap<String, PathBuf>,
        policy: Policy,
        model: Arc<dyn ModelProvider>,
        worker_model: Arc<dyn ModelProvider>,
        io: Arc<dyn InstanceIo>,
    ) -> Result<Self> {
        ensure!(
            root.is_absolute() && !instance.trim().is_empty(),
            "absolute instance directory and identity required"
        );
        let configured_project = policy.project.as_ref().map(|grant| grant.id.clone());
        ensure!(
            repositories.is_empty() || repositories.keys().eq(configured_project.iter()),
            "legacy repository must match the default grant"
        );
        tokio::fs::create_dir_all(root).await?;
        let root = std::fs::canonicalize(root)?;
        let workspace = root.join("workspace");
        let mut verified = BTreeMap::new();
        for (id, source) in repositories {
            ensure!(source.is_absolute(), "absolute repository path required");
            let repository = std::fs::canonicalize(source)?;
            ensure!(
                !root.starts_with(&repository) && !repository.starts_with(&root),
                "instance state and repository must be separate"
            );
            let git = crate::service::git::GitService::resolve_worktree_repository(&repository)
                .await
                .map_err(|e| anyhow!("local Git repository required: {e}"))?;
            ensure!(
                repository == git.query_path && git.worktree_git_marker.exists(),
                "expected local repository root"
            );
            verified.insert(id.clone(), repository);
        }
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.join("host.lock"))?;
        fs2::FileExt::try_lock_exclusive(&lock).context("agent instance already running")?;
        let path = root.join("binding.json");
        let db = root.join("instance.sqlite");
        let saved = JsonFileStore.read_optional::<Binding>(&path).await?;
        if let Some(b) = &saved {
            ensure!(
                (b.version == 1 || b.version == 2 && io.product_model(false).is_some())
                    && b.instance == instance,
                "agent instance mismatch"
            );
            ensure!(
                db.is_file() && db.metadata()?.len() > 0 && workspace.is_dir(),
                "incomplete instance state"
            );
            engine::Store::read(&SqliteStore::open(&db)?, instance)
                .context("missing or invalid instance record")?;
            for (id, repo) in &verified {
                ensure!(
                    b.repositories.get(id).is_none_or(|p| p == repo),
                    "project ID already bound to a different repository"
                );
            }
        } else {
            ensure!(
                !db.exists() && !root.join("project.sqlite").exists(),
                "missing instance binding or incompatible state"
            );
            tokio::fs::create_dir_all(&workspace).await?;
        }
        ensure!(
            std::fs::canonicalize(&workspace)? == workspace,
            "invalid instance workspace"
        );
        // Runtime ownership follows actual session workspaces. The source checkout
        // is only a baseline for WorktreeService, never a session working directory.
        let ownership = CoreRuntimeOwnership::embedded(
            &crate::infrastructure::get_path_manager_arc(),
            "superagent",
        );
        if io.product_model(false).is_some() {
            native::product::install_protocol_tools().await?;
        } else {
            ownership.ensure_local_workspace(&workspace)?;
        }
        let upgrade = saved
            .as_ref()
            .is_some_and(|b| b.version == 1 && io.product_model(false).is_some());
        let mut binding = match saved {
            Some(mut b) if upgrade => {
                // Keep the SDK transcript untouched in its original store.
                // Preserve the instance identity used by existing ticket links.
                b.main_session = native::product::create(
                    &workspace,
                    io.product_model(false).context("missing model")?,
                    false,
                    "SuperAgent",
                    Some(b.main_session),
                )
                .await?;
                b.version = 2;
                b
            }
            Some(b) => b,
            None => Binding {
                version: if io.product_model(false).is_some() {
                    2
                } else {
                    1
                },
                instance: instance.into(),
                repositories: BTreeMap::new(),
                main_session: native::create_session(
                    io.product_model(false),
                    false,
                    &root,
                    &workspace,
                    model.clone(),
                    "SuperAgent",
                )
                .await?,
            },
        };
        let mut engine = Engine::open(SqliteStore::open(db)?, instance, policy.clone())?;
        let stored = engine.snapshot()?.policy;
        ensure!(
            stored == policy || policy.version > stored.version,
            "policy changes require a higher version"
        );
        if upgrade
            || !path.exists()
            || verified
                .keys()
                .any(|id| !binding.repositories.contains_key(id))
        {
            binding.repositories.extend(verified);
            JsonFileStore.write_atomic_strict(&path, &binding).await?;
        }
        // Apply removals before reconciling any previously running worker.
        if stored != policy {
            engine.handle(
                &format!("startup/policy/{}", policy.version),
                Authority::Operator,
                Command::SetPolicy(policy),
                now(),
            )?;
        }
        let host = Self(Arc::new(Inner {
            _lock: lock,
            ownership,
            root,
            binding,
            configured_project,
            engine: Mutex::new(engine),
            model,
            worker_model,
            io,
            notify: Notify::new(),
            active: Mutex::default(),
            main: Default::default(),
            driver: Default::default(),
        }));
        host.reconcile_running().await?;
        if host.uses_product_sessions() {
            native::product::conversation::restore_bindings(&host)?;
        }
        Ok(host)
    }
    pub fn instance_id(&self) -> &str {
        &self.0.binding.instance
    }
    pub fn uses_product_sessions(&self) -> bool {
        self.0.io.product_model(false).is_some()
    }
    pub fn conversation_agent(&self, worker: bool) -> Option<&'static str> {
        use crate::agentic::agents::superagent::{MAIN, WORKER};
        self.uses_product_sessions()
            .then_some(if worker { WORKER } else { MAIN })
    }
    pub fn session_running(&self, session: &str) -> bool {
        native::product::running(session)
    }
    pub fn main_workspace(&self) -> PathBuf {
        self.0.root.join("workspace")
    }
    pub fn main_session(&self) -> &str {
        &self.0.binding.main_session
    }
    fn engine(&self) -> Result<MutexGuard<'_, Coordinator>> {
        self.0
            .engine
            .lock()
            .map_err(|_| anyhow!("instance engine unavailable"))
    }
    pub fn snapshot(&self) -> Result<Snapshot> {
        Ok(self.engine()?.snapshot()?)
    }
    pub fn attempts(&self, ticket: Id) -> Result<Vec<engine::Attempt>> {
        Ok(self.engine()?.attempts(ticket)?)
    }
    pub fn audit(&self, after: u64, limit: usize) -> Result<Vec<engine::Audit>> {
        Ok(self.engine()?.audit(after, limit)?)
    }
    pub fn reply_receipt(&self, effect: Id) -> Result<Option<String>> {
        Ok(self.engine()?.reply_receipt(effect)?)
    }

    /// The caller authenticates the source or operator. Runtime observations and
    /// model identities cannot be injected through this port.
    pub fn submit(&self, id: &str, command: Command) -> Result<Receipt> {
        ensure!(!id.trim().is_empty(), "empty request ID");
        if let Command::SetPolicy(policy) = &command {
            ensure!(
                policy
                    .project
                    .as_ref()
                    .is_none_or(|g| Some(&g.id) == self.0.configured_project.as_ref()),
                "project not registered for this instance"
            );
        }
        let authority = match command {
            Command::Receive(_)
            | Command::Confirm { .. }
            | Command::Signal { .. }
            | Command::Link { .. }
            | Command::Revoke { .. } => Authority::Host,
            Command::Stop { .. }
            | Command::Answer { .. }
            | Command::Retry { .. }
            | Command::Requeue { .. }
            | Command::SetPolicy(_) => Authority::Operator,
            _ => return Err(engine::Error::Forbidden.into()),
        };
        let receipt = self
            .engine()?
            .handle(&format!("caller/{id}"), authority, command, now())?;
        self.0.notify.notify_one();
        Ok(receipt)
    }

    fn observe(&self, c: &Claim, outcome: Outcome) -> Result<()> {
        let worker = match (&c.effect, &outcome) {
            (Effect::PrepareAssignment { assignment, .. }, Outcome::Prepared(res))
                if self.uses_product_sessions() =>
            {
                Some((assignment.clone(), res.session.clone()))
            }
            _ => None,
        };
        let id = format!("observe/{}/{}", c.lease.effect, c.lease.epoch);
        let result = self.engine()?.handle(
            &id,
            Authority::Host,
            Command::Observe {
                lease: c.lease.clone(),
                outcome,
            },
            now(),
        );
        self.0.notify.notify_one();
        match result {
            // A concurrent stop or replacement fenced this operation.
            Err(engine::Error::Stale) => Ok(()),
            other => {
                other?;
                if let Some((assignment, session)) = worker {
                    native::product::conversation::bind(self, &session, Some(assignment))?;
                }
                Ok(())
            }
        }
    }

    fn can_start(&self, c: &Claim) -> Result<bool> {
        let check = self.engine()?.check_execute(&c.lease, now());
        match check {
            Ok(()) => Ok(true),
            Err(engine::Error::Stale) => {
                // This driver has not started the effect. The lease may still
                // exist if authority was paused or a reply was withdrawn.
                self.observe(c, Outcome::Absent { retry_after: 0 })?;
                Ok(false)
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Run until shutdown. Slow native calls run outside engine transactions.
    /// Shutdown drains active turns. Use Stop to cancel an assignment.
    pub async fn serve(&self, shutdown: CancellationToken) -> Result<()> {
        let _driver = self
            .0
            .driver
            .try_lock()
            .context("instance driver already active")?;
        let mut jobs = JoinSet::new();
        let mut result = self.dispatch(&shutdown, &mut jobs).await;
        // Do not drop unrelated turns when a sibling reports a host error.
        while let Some(done) = jobs.join_next().await {
            result = result.and(done.map_err(anyhow::Error::from).and_then(|r| r));
        }
        result
    }

    async fn dispatch(
        &self,
        shutdown: &CancellationToken,
        jobs: &mut JoinSet<Result<()>>,
    ) -> Result<()> {
        loop {
            if shutdown.is_cancelled() {
                break;
            }
            let claim = self.engine()?.claim_due("local", now(), LEASE_MS)?;
            if let Some(c) = claim {
                let this = self.clone();
                let id = c.lease.effect;
                let token = CancellationToken::new();
                {
                    let mut active = self
                        .0
                        .active
                        .lock()
                        .map_err(|_| anyhow!("active turns unavailable"))?;
                    if active.contains_key(&id) {
                        self.observe(
                            &c,
                            Outcome::Unknown {
                                inspect_after: 1000,
                            },
                        )?;
                        continue;
                    }
                    active.insert(id, token.clone());
                }
                let registration = Active {
                    host: this.clone(),
                    id,
                };
                jobs.spawn(async move {
                    let _registration = registration;
                    this.execute(c, token).await
                });
                continue;
            }
            let due = self.engine()?.next_due()?;
            tokio::select! {
                _=shutdown.cancelled()=>break,
                _=self.0.notify.notified()=>{},
                _=tokio::time::sleep(Duration::from_millis(due.unwrap_or_default().saturating_sub(now()))),if due.is_some()=>{},
                Some(done)=jobs.join_next(),if !jobs.is_empty()=>done??,
            }
        }
        Ok(())
    }

    async fn execute(&self, c: Claim, token: CancellationToken) -> Result<()> {
        if let Effect::CancelExecution { operation, .. } = &c.effect {
            let active = self
                .0
                .active
                .lock()
                .map_err(|_| anyhow!("active turns unavailable"))?
                .get(operation)
                .cloned();
            if let Some(token) = active {
                token.cancel();
                return self.observe(&c, Outcome::Unknown { inspect_after: 100 });
            }
            return self.cancel_settled(&c, *operation).await;
        }
        if matches!(c.effect, Effect::SendReply { .. }) {
            if c.mode == Mode::Execute && !self.can_start(&c)? {
                return Ok(());
            }
            let result = self.0.io.reply(&c).await;
            return self.observe(&c, result);
        }
        if c.mode == Mode::Inspect {
            return self.inspect(&c).await;
        }
        if !self.can_start(&c)? {
            return Ok(());
        }
        match &c.effect {
            Effect::PrepareAssignment {
                assignment,
                mandate,
            } => {
                match self.prepare(assignment, &mandate.goal).await {
                    Ok(resources) => self.observe(&c, Outcome::Prepared(resources)),
                    Err(error) => {
                        warn!(
                            "SuperAgent Worker preparation failed for ticket {}: {error}",
                            assignment.ticket
                        );
                        // No worker turn was submitted. Keep possible resources
                        // claimed for reconciliation instead of deleting them.
                        self.observe(
                            &c,
                            Outcome::Failed {
                                reason:
                                    "Assignment preparation failed. Check the host diagnostics."
                                        .into(),
                            },
                        )
                    }
                }
            }
            Effect::WakeMain(_) => {
                let _exclusive = self.0.main.lock().await;
                self.native_turn(&c, token).await
            }
            Effect::SubmitInputs { .. } => self.native_turn(&c, token).await,
            _ => unreachable!(),
        }
    }
}

struct Active {
    host: InstanceHost,
    id: Id,
}
impl Drop for Active {
    fn drop(&mut self) {
        if let Ok(mut active) = self.host.0.active.lock() {
            active.remove(&self.id);
        }
        self.host.0.notify.notify_one();
    }
}
