//! Embedded, local project agent. Only the owning host may supply authenticated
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
    collections::HashMap,
    fs::File,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
pub use superagent_engine as engine;
use superagent_sqlite::SqliteStore;
use tokio::{sync::Notify, task::JoinSet};

mod native;
mod recovery;
#[cfg(test)]
mod tests;
mod workspace;

/// Trusted application callbacks. An inspection must never send a message.
/// The host keeps external receipts keyed by project and effect ID.
#[async_trait::async_trait]
pub trait ProjectIo: Send + Sync {
    async fn approve_file(&self, _run: &Run, _request: &PermissionRequest) -> bool {
        false
    }
    async fn reply(&self, claim: &Claim) -> Outcome;
}

#[derive(Clone)]
pub struct ProjectHost(Arc<Inner>);
type Project = Engine<SqliteStore>;

struct Inner {
    _lock: File,
    ownership: CoreRuntimeOwnership,
    root: PathBuf,
    binding: Binding,
    engine: Mutex<Project>,
    model: Arc<dyn ModelProvider>,
    io: Arc<dyn ProjectIo>,
    notify: Notify,
    active: Mutex<HashMap<Id, CancellationToken>>,
    main: tokio::sync::Mutex<()>,
    driver: tokio::sync::Mutex<()>,
}

#[derive(Serialize, Deserialize)]
struct Binding {
    version: u32,
    project: String,
    repository: PathBuf,
    main_session: String,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
const LEASE_MS: u64 = 600_000;

impl ProjectHost {
    /// Resolve a previously approved product model through the existing factory.
    /// Configuration changes require fresh approval from the owning application.
    pub async fn open_configured(
        root: &Path,
        repository: &Path,
        project: &str,
        policy: Policy,
        model_id: &str,
        fingerprint: &str,
        io: Arc<dyn ProjectIo>,
    ) -> Result<Self> {
        let factory = crate::infrastructure::ai::get_global_ai_client_factory().await?;
        let model = factory
            .get_client_by_approved_binding(model_id, fingerprint)
            .await?;
        Self::open_local(root, repository, project, policy, model, io).await
    }

    /// Use a private data directory outside all checkouts. One exclusive driver
    /// per project root. Sessions additionally take their native writer locks.
    pub async fn open_local(
        root: &Path,
        repository: &Path,
        project: &str,
        policy: Policy,
        model: Arc<dyn ModelProvider>,
        io: Arc<dyn ProjectIo>,
    ) -> Result<Self> {
        ensure!(
            root.is_absolute() && repository.is_absolute(),
            "local absolute paths required"
        );
        let repository = std::fs::canonicalize(repository)?;
        let git = crate::service::git::GitService::resolve_worktree_repository(&repository)
            .await
            .map_err(|e| anyhow!("local Git repository required: {e}"))?;
        ensure!(
            repository == git.query_path && git.worktree_git_marker.exists(),
            "expected local repository root"
        );
        let ownership = CoreRuntimeOwnership::embedded(
            &crate::infrastructure::get_path_manager_arc(),
            "project-agent",
        );
        ownership.ensure_local_workspace(&repository)?;
        tokio::fs::create_dir_all(root).await?;
        let root = std::fs::canonicalize(root)?;
        ensure!(
            !root.starts_with(&repository),
            "private state must be outside the repository"
        );
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.join("host.lock"))?;
        fs2::FileExt::try_lock_exclusive(&lock).context("project host already running")?;
        let path = root.join("binding.json");
        let db = root.join("project.sqlite");
        let binding = match JsonFileStore.read_optional::<Binding>(&path).await? {
            Some(b) => {
                ensure!(
                    b.version == 1 && b.repository == repository && b.project == project,
                    "project binding mismatch"
                );
                ensure!(
                    db.is_file() && db.metadata()?.len() > 0,
                    "project database missing"
                );
                engine::Store::read(&SqliteStore::open(&db)?, project)
                    .context("missing or invalid project record")?;
                b
            }
            None => {
                ensure!(!db.exists(), "missing binding for existing project");
                let main = root.join("main");
                tokio::fs::create_dir_all(&main).await?;
                let session =
                    native::create_session(&root, &main, model.clone(), "Project orchestrator")
                        .await?;
                let b = Binding {
                    version: 1,
                    project: project.into(),
                    repository,
                    main_session: session,
                };
                let _ = Engine::open(SqliteStore::open(&db)?, project, policy.clone())?;
                JsonFileStore.write_atomic_strict(&path, &b).await?;
                b
            }
        };
        let engine = Engine::open(SqliteStore::open(db)?, project, policy)?;
        let host = Self(Arc::new(Inner {
            _lock: lock,
            ownership,
            root,
            binding,
            engine: Mutex::new(engine),
            model,
            io,
            notify: Notify::new(),
            active: Mutex::default(),
            main: Default::default(),
            driver: Default::default(),
        }));
        host.reconcile_running().await?;
        Ok(host)
    }
    pub fn main_session(&self) -> &str {
        &self.0.binding.main_session
    }
    fn engine(&self) -> Result<MutexGuard<'_, Project>> {
        self.0
            .engine
            .lock()
            .map_err(|_| anyhow!("project engine unavailable"))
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
        let authority = match command {
            Command::Receive(_)
            | Command::Confirm { .. }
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
            .context("project driver already active")?;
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
            Effect::PrepareAssignment { assignment, .. } => {
                match self.prepare(assignment).await {
                    Ok(resources) => self.observe(&c, Outcome::Prepared(resources)),
                    Err(error) => {
                        warn!(
                            "Project worker preparation failed for ticket {}: {error}",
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
    host: ProjectHost,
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
