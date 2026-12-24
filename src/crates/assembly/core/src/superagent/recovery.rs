use super::*;
use openbitfun_services_core::{
    session::{
        SessionStorageLayout, StoredDialogTurnFile, TurnStatus, SESSION_STORAGE_SCHEMA_VERSION,
    },
    workspace_identity::{canonicalize_local_workspace_root, local_workspace_runtime_key},
};

/// Commit the native identity before allowing the first model request.
#[derive(Serialize, Deserialize)]
pub(super) struct Launch {
    pub version: u32,
    pub operation: Id,
    pub workspace: PathBuf,
    pub session: String,
    pub turn: String,
    pub run: Option<Run>,
    pub through: u64,
}

impl InstanceHost {
    pub(super) fn launch_path(&self, id: Id) -> PathBuf {
        self.0.root.join(format!("turn-{id}.json"))
    }
    async fn launch(&self, id: Id) -> Result<Option<Launch>> {
        let launch = JsonFileStore
            .read_optional::<Launch>(&self.launch_path(id))
            .await?;
        if let Some(l) = &launch {
            ensure!(
                matches!(l.version, 1 | 2) && l.operation == id,
                "invalid launch record"
            );
            if let Some(r) = &l.run {
                ensure!(
                    r.instance == self.instance_id() && r.session == l.session && r.turn == id,
                    "invalid worker identity"
                );
                let (res, path) = self
                    .resources(&r.assignment)
                    .await?
                    .context("missing resources")?;
                ensure!(
                    path == l.workspace && r.session == res.session,
                    "assignment mismatch"
                );
            } else {
                ensure!(
                    l.session == self.main_session() && l.workspace == self.main_workspace(),
                    "main session mismatch"
                );
            }
        }
        Ok(launch)
    }
    async fn terminal(&self, l: &Launch) -> Result<Option<bool>> {
        if l.version == 2 {
            return native::product::terminal(l).await;
        }
        let (_, normalized) =
            canonicalize_local_workspace_root(&l.workspace).map_err(anyhow::Error::msg)?;
        let layout = SessionStorageLayout::new(
            self.0
                .root
                .join("projects")
                .join(local_workspace_runtime_key(&normalized))
                .join("sessions"),
        );
        let _writer = openbitfun_services_core::session::SessionWriteLock::try_acquire(
            layout.sessions_root(),
            &l.session,
        )?;
        for (_, path) in layout
            .list_indexed_turn_paths(&l.session)
            .await?
            .into_iter()
            .rev()
        {
            let file = JsonFileStore
                .read_optional::<StoredDialogTurnFile>(&path)
                .await?
                .context("missing native turn")?;
            ensure!(
                file.schema_version <= SESSION_STORAGE_SCHEMA_VERSION
                    && file.turn.session_id == l.session,
                "invalid native record"
            );
            if file.turn.turn_id == l.turn {
                return Ok(match file.turn.status {
                    TurnStatus::Completed => Some(true),
                    TurnStatus::Error | TurnStatus::Cancelled => Some(false),
                    TurnStatus::InProgress => None,
                });
            }
        }
        Ok(None)
    }
    pub(super) fn finish(&self, l: &Launch, success: bool) -> Result<()> {
        let run = l.run.clone().context("worker identity missing")?;
        let r = self.engine()?.handle(
            &format!("finish/{}", l.operation),
            Authority::Host,
            Command::Finish {
                run,
                success,
                consumed_through: l.through,
            },
            now(),
        );
        self.0.notify.notify_one();
        match r {
            Err(engine::Error::Stale) => Ok(()),
            r => {
                r?;
                Ok(())
            }
        }
    }
    /// An interrupted native turn may require tool reconciliation. Keep its slot
    /// reserved until the owner can establish the actual terminal outcome.
    pub async fn reconcile_running(&self) -> Result<Vec<Run>> {
        let mut uncertain = Vec::new();
        for run in self.snapshot()?.running {
            if self
                .0
                .active
                .lock()
                .map_err(|_| anyhow!("active turns unavailable"))?
                .contains_key(&run.turn)
            {
                continue;
            }
            if let Some(l) = self.launch(run.turn).await? {
                ensure!(l.run.as_ref() == Some(&run), "native turn mismatch");
                let context = match self.engine()?.worker_context(&run) {
                    Ok(context) => context,
                    Err(engine::Error::Stale) => continue,
                    Err(error) => return Err(error.into()),
                };
                ensure!(
                    context.inputs.last().map(|input| input.seq) == Some(l.through),
                    "worker input watermark mismatch"
                );
                if let Some(success) = self.terminal(&l).await? {
                    self.finish(&l, success)?;
                    continue;
                }
            }
            uncertain.push(run)
        }
        Ok(uncertain)
    }
    pub(super) async fn cancel_settled(&self, c: &Claim, id: Id) -> Result<()> {
        // Only this process holds the private host lock. A missing launch
        // cannot have entered the provider, which waits for the durable record.
        if let Some(l) = self.launch(id).await? {
            if self.terminal(&l).await?.is_none() {
                return self.observe(
                    c,
                    Outcome::Unknown {
                        inspect_after: 5000,
                    },
                );
            }
        }
        self.observe(c, Outcome::Cancelled)
    }
    pub(super) async fn inspect(&self, c: &Claim) -> Result<()> {
        let unknown = Outcome::Unknown {
            inspect_after: 5000,
        };
        match &c.effect {
            Effect::PrepareAssignment { assignment, .. } => {
                let outcome = match self.resources(assignment).await? {
                    Some((res, _)) => Outcome::Prepared(res),
                    None => unknown,
                };
                self.observe(c, outcome)
            }
            Effect::WakeMain(_) | Effect::SubmitInputs { .. } => {
                let Some(l) = self.launch(c.lease.effect).await? else {
                    return self.observe(c, unknown);
                };
                let Some(success) = self.terminal(&l).await? else {
                    return self.observe(c, unknown);
                };
                match &c.effect {
                    Effect::SubmitInputs { run, context } => {
                        ensure!(
                            l.run.as_ref() == Some(run)
                                && context.inputs.last().map(|i| i.seq) == Some(l.through),
                            "submission mismatch"
                        );
                        self.observe(c, Outcome::Started)?;
                        self.finish(&l, success)
                    }
                    _ => {
                        ensure!(l.run.is_none(), "unexpected worker receipt");
                        self.observe(
                            c,
                            Outcome::Failed {
                                reason: "Main turn ended without a decision".into(),
                            },
                        )
                    }
                }
            }
            _ => unreachable!(),
        }
    }
}
