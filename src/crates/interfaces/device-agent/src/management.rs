//! Trusted device controls. No webhook or model can construct an operator request.
use super::*;
use engine::{Command, Phase};
use openbitfun_services_core::json_store::JsonFileStore;
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::{sync::Mutex, task::JoinHandle};

#[derive(Serialize, Deserialize)]
pub struct DeviceAgentRequest {
    #[serde(default = "default_instance")]
    instance: String,
    #[serde(flatten)]
    action: Action,
}
#[derive(Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    View,
    SessionCatalog,
    SessionPage {
        session: String,
        before: Option<usize>,
        cursor: Option<String>,
    },
    SessionInput {
        session: String,
        id: String,
        text: String,
        revision: Option<u64>,
    },
    Watch {
        cursor: String,
    },
    CheckGithub {
        settings: Settings,
        #[serde(default)]
        credentials: github::Secrets,
    },
    DetectGithub {
        repository: String,
    },
    Save {
        #[serde(default)]
        credentials: github::Secrets,
        settings: Settings,
    },
    Pause {
        version: u64,
        paused: bool,
    },
    Disable {
        version: u64,
    },
    Send {
        id: String,
        text: String,
        ticket: Option<u64>,
    },
    Stop {
        ticket: u64,
    },
    Retry {
        ticket: u64,
        revision: u64,
    },
    Answer {
        ticket: u64,
        revision: u64,
        text: String,
    },
    Permit {
        id: String,
        approve: bool,
    },
    Requeue {
        effect: u64,
        revision: u64,
    },
    Resolve {
        id: String,
        receipt: Option<String>,
    },
    Skip {
        id: String,
    },
    Diff {
        ticket: u64,
    },
    Publish {
        ticket: u64,
        revision: u64,
        digest: String,
    },
    Reconcile {
        ticket: u64,
        revision: u64,
    },
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    #[serde(default)]
    github: github::Options,
    version: u64,
    enabled: bool,
    paused: bool,
    model: String,
    worker_model: String,
    workers: u32,
    repository: String,
    allow_write: bool,
    project_actors: String,
    port: u16,
    bindings: Vec<Binding>,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            github: Default::default(),
            version: 0,
            enabled: false,
            paused: false,
            model: "primary".into(),
            worker_model: String::new(),
            workers: 1,
            repository: String::new(),
            allow_write: false,
            project_actors: String::new(),
            port: 8787,
            bindings: vec![],
        }
    }
}

impl Settings {
    fn config(&self, instance: &str) -> Result<Config> {
        ensure!(
            !self.model.trim().is_empty() && self.workers > 0,
            "model and positive worker count required"
        );
        let target = format!("superagent:{instance}");
        let mut bindings = self.bindings.clone();
        for rule in bindings.iter_mut().filter(|r| r.connection == "github") {
            self.github.materialize(rule)?;
        }
        let mut actors = vec!["device:owner".to_string()];
        let mut names = std::collections::HashSet::new();
        let mut paths = std::collections::HashSet::new();
        for b in &bindings {
            ensure!(
                paths.insert((&b.connection, &b.path)),
                "duplicate binding path"
            );
            if b.connection == "github" {
                ensure!(
                    b.path.len() <= 3
                        && b.path
                            .iter()
                            .chain(&b.actors)
                            .all(|v| v.parse::<u64>().is_ok_and(|n| n > 0)),
                    "invalid issue, PR or review number"
                );
            } else {
                ensure!(
                    b.path.len() <= 2,
                    "expected Feishu chat ID and optional thread"
                );
            }
            ensure!(
                matches!(b.connection.as_str(), "github" | "feishu")
                    && !b.path.is_empty()
                    && b.path.iter().all(|s| !s.trim().is_empty())
                    && !b.actors.is_empty()
                    && b.actors.iter().all(|s| !s.trim().is_empty())
                    && b.id != "device"
                    && !b.id.trim().is_empty()
                    && names.insert(&b.id),
                "invalid channel, binding ID, path or actor allowlist"
            );
            ensure!(
                b.target == target
                    || b.target
                        .strip_prefix("session:")
                        .is_some_and(|s| !s.trim().is_empty()),
                "invalid binding target"
            );
            if b.enabled && b.target == target {
                actors.extend(b.actors.iter().map(|a| format!("{}:{a}", b.connection)));
            }
        }
        actors.sort();
        actors.dedup();
        bindings.push(Binding {
            id: "device".into(),
            connection: "device".into(),
            path: vec!["owner".into()],
            target,
            actors: vec!["owner".into()],
            enabled: true,
            require_addressed: true,
            reply: true,
        });
        let mut repositories = BTreeMap::new();
        let project = if self.repository.is_empty() {
            ensure!(
                !self.allow_write && self.project_actors.trim().is_empty(),
                "project grant requires a repository"
            );
            None
        } else {
            ensure!(!self.repository.contains("://") && !self.repository.starts_with(r"\\") && !self.repository.starts_with("//") && Path::new(&self.repository).is_absolute(),
                "SSH, Docker and detached execution are unsupported. Select a local Git root on the target device");
            let root =
                std::fs::canonicalize(&self.repository).context("local project unavailable")?;
            let id = format!(
                "git-{:x}",
                Sha256::digest(root.to_str().context("invalid path")?.as_bytes())
            );
            repositories.insert(id.clone(), root);
            let mut granted = vec!["device:owner".to_string()];
            for actor in self
                .project_actors
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let actor = if actor.starts_with("feishu:") {
                    actor.to_owned()
                } else {
                    format!(
                        "github:{}",
                        self.github
                            .member(actor.strip_prefix("github:").unwrap_or(actor))?
                    )
                };
                ensure!(
                    actors.contains(&actor),
                    "project actor must belong to an enabled instance binding"
                );
                granted.push(actor.to_owned());
            }
            granted.sort();
            granted.dedup();
            Some(engine::ProjectGrant {
                id,
                actors: granted,
                allow_write: self.allow_write,
            })
        };
        Ok(Config {
            instance: instance.into(),
            state_root: None,
            repositories,
            port: self.port,
            model: self.model.clone(),
            bindings,
            policy: engine::Policy {
                version: self.version,
                workers: self.workers,
                actors,
                allow_write: self.allow_write,
                paused: self.paused,
                project,
            },
        })
    }
}

struct LocalSender;
#[async_trait]
impl webhooks::Transport for LocalSender {
    async fn post(&self, reply: &threadport::Reply) -> threadport::Outcome {
        // The journal trigger saved the response in the device feed atomically.
        threadport::Outcome::Sent(format!("device/{}", reply.id))
    }
}
struct Live {
    github: Option<Arc<github::Connection>>,
    // Engine history is fetched separately per ticket. Reuse it across
    // unchanged long polls instead of rereading the full store for every row.
    attempts: Mutex<BTreeMap<u64, (u64, Vec<engine::Attempt>)>>,
    host: InstanceHost,
    io: Arc<operator::LocalIo>,
    stop: CancellationToken,
    job: JoinHandle<Result<()>>,
}
fn managed_hooks(cfg: &Config) -> Result<Hooks> {
    let other: Vec<_> = cfg
        .bindings
        .iter()
        .filter(|r| r.connection != "github")
        .cloned()
        .collect();
    Hooks::configured(&other)
}
impl Live {
    async fn start(instance: &str, s: &Settings) -> Result<Self> {
        let factory = openbitfun_core::infrastructure::ai::AIClientFactory::get_global().await?;
        let model = factory.get_client_resolved(&s.model).await?;
        let worker = if s.worker_model.trim().is_empty() {
            model.clone()
        } else {
            factory.get_client_resolved(&s.worker_model).await?
        };
        Self::launch(s.config(instance)?, s, model, worker).await
    }
    async fn launch(
        cfg: Config,
        s: &Settings,
        model: Arc<dyn ModelProvider>,
        worker: Arc<dyn ModelProvider>,
    ) -> Result<Self> {
        let mut hooks = managed_hooks(&cfg)?;
        let github = s.github.attach(&cfg, &mut hooks).await?;
        hooks.senders.push(("device", Arc::new(LocalSender)));
        let listener = if hooks.github.is_some() || hooks.feishu.is_some() {
            ensure!(cfg.port != 0, "webhook port required");
            Some(tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, cfg.port)).await?)
        } else {
            None
        };
        let mut service =
            Service::open_models(&cfg, model, worker, None, hooks.identities.clone(), true).await?;
        if let Some(connection) = github.clone() {
            hooks.readers.push(connection);
        }
        service.github = github.clone();
        let stop = CancellationToken::new();
        Ok(Self {
            github,
            attempts: Default::default(),
            host: service.host.clone(),
            io: service.io.clone(),
            job: tokio::spawn(service.serve(hooks, listener, stop.clone())),
            stop,
        })
    }
    async fn close(self) -> Result<()> {
        self.io.pending.lock().await.clear();
        self.stop.cancel();
        self.job.await?
    }

    async fn apply(&self, action: Action) -> Result<Option<Value>> {
        let host = &self.host;
        let queue = &self.io.queue;
        match action {
            Action::Send { id, text, ticket } => {
                ensure!(
                    !text.trim().is_empty()
                        && text.len() <= 65536
                        && !id.is_empty()
                        && id.len() <= 128,
                    "invalid input"
                );
                let mut path = vec!["owner".into()];
                if let Some(ticket) = ticket {
                    let snapshot = host.snapshot()?;
                    ensure!(
                        snapshot
                            .tickets
                            .iter()
                            .any(|t| t.assignment.ticket == ticket
                                && !matches!(t.phase, Phase::Stopping | Phase::Stopped)
                                && snapshot
                                    .policy
                                    .project
                                    .as_ref()
                                    .is_some_and(|g| g.id == t.assignment.project)),
                        "inactive ticket"
                    );
                    path.push(format!("ticket-{ticket}"));
                    host.submit(
                        &format!("owner/link/{ticket}"),
                        Command::Link {
                            thread: store::thread("device", &path)?,
                            ticket,
                        },
                    )?;
                } else {
                    path.push(format!("message-{id}"));
                }
                let ack = queue
                    .ingest(threadport::Event {
                        connection: "device".into(),
                        id: id.clone(),
                        path,
                        actor: "owner".into(),
                        addressed: true,
                        from_self: false,
                        text,
                        reply_to: Some(id),
                    })
                    .await?;
                ensure!(ack.denial.is_none(), "message denied: {:?}", ack.denial);
                queue.accept_one(host).await?;
            }
            Action::Stop { ticket } => {
                host.submit(&format!("stop/{ticket}"), Command::Stop { ticket })?;
            }
            Action::Answer {
                ticket,
                revision,
                text,
            } => {
                host.submit(
                    &format!("answer/{ticket}/{revision}"),
                    Command::Answer {
                        ticket,
                        revision,
                        text,
                    },
                )?;
            }
            Action::Retry { ticket, revision } => {
                ensure!(
                    host.snapshot()?
                        .tickets
                        .iter()
                        .any(|t| t.assignment.ticket == ticket && t.revision == revision),
                    "stale ticket"
                );
                host.submit(
                    &format!("retry/{ticket}/{revision}"),
                    Command::Retry { ticket },
                )?;
            }
            Action::Requeue { effect, revision } => {
                ensure!(host.snapshot()?.revision == revision, "stale effect");
                host.submit(
                    &format!("retry-effect/{effect}/{revision}"),
                    Command::Requeue { effect },
                )?;
            }
            Action::Permit { id, approve } => {
                let (_, tx) = self
                    .io
                    .pending
                    .lock()
                    .await
                    .remove(&id)
                    .context("unknown permission")?;
                tx.send(approve)
                    .map_err(|_| anyhow!("permission expired"))?;
            }
            Action::Resolve { id, receipt } => {
                let result = match receipt {
                    Some(r) => {
                        ensure!(!r.trim().is_empty(), "receipt required");
                        threadport::Outcome::Sent(r)
                    }
                    None => threadport::Outcome::Retryable,
                };
                self.io.resolve(&id, result).await?;
            }
            Action::Skip { id } => queue.run(move |b| b.skip_ordinary(&id)).await?,
            Action::Diff { ticket } => {
                let mut preview = delivery::preview(host, queue, ticket).await?;
                let selected = self.github.as_ref().and_then(|gh| {
                    gh.repos.iter().find(|r| {
                        r.push
                            && preview["repository"]
                                .as_str()
                                .is_some_and(|name| r.full_name.eq_ignore_ascii_case(name))
                    })
                });
                if selected.is_none() {
                    preview["can_publish"] = json!(false);
                }
                return Ok(Some(preview));
            }
            Action::Publish {
                ticket,
                revision,
                digest,
            } => {
                delivery::publish(
                    host,
                    queue,
                    ticket,
                    revision,
                    &digest,
                    self.github.as_deref(),
                )
                .await?
            }
            Action::Reconcile { ticket, revision } => {
                delivery::reconcile(
                    host,
                    queue,
                    ticket,
                    revision,
                    self.github
                        .as_deref()
                        .context("GitHub connection required")?,
                )
                .await?
            }
            _ => anyhow::bail!("invalid instance operation"),
        }
        Ok(None)
    }

    async fn catalog(&self, only: Option<&str>) -> Result<Vec<transcript::Row>> {
        let host = &self.host;
        let mut main = transcript::Row::new(
            host.instance_id(),
            host.main_session().into(),
            host.main_workspace(),
        )?;
        main.running = self.io.transcripts.running(&main.session_id);
        if only == Some(&main.session_id) {
            return Ok(vec![main]);
        }
        let mut rows = if only.is_none() { vec![main] } else { vec![] };
        let snapshot = host.snapshot()?;
        let mut history = self.attempts.lock().await;
        for t in snapshot.tickets.iter().rev() {
            let id = t.assignment.ticket;
            let item = history.entry(id).or_default();
            if item.0 != t.revision || item.1.is_empty() {
                *item = (t.revision, host.attempts(id)?);
            }
            for a in item.1.iter().rev() {
                let Some(res) = &a.resources else { continue };
                if only.is_some_and(|id| id != res.session) {
                    continue;
                }
                let Some(workspace) = res.workspace.as_deref() else {
                    continue;
                };
                // An operator can remove a finished worktree. Its stale receipt
                // must not prevent the other sessions from being discovered.
                if !Path::new(workspace).is_dir() {
                    continue;
                }
                let mut row = transcript::Row::new(
                    host.instance_id(),
                    res.session.clone(),
                    workspace.into(),
                )?;
                row.ticket = Some(id);
                row.generation = Some(a.assignment.generation);
                row.title = format!(
                    "Worker #{id}.{} · {}",
                    a.assignment.generation,
                    t.objective.chars().take(80).collect::<String>()
                );
                row.current = a.assignment == t.assignment;
                row.phase = Some(a.phase.clone());
                row.running = self.io.transcripts.running(&res.session);
                row.can_send = row.current
                    && !matches!(t.phase, Phase::Stopped | Phase::Stopping | Phase::Dropped)
                    && snapshot
                        .policy
                        .project
                        .as_ref()
                        .is_some_and(|p| p.id == a.assignment.project);
                row.can_answer = row.can_send && t.phase == Phase::AwaitingAnswer;
                row.revision = t.revision;
                rows.push(row);
                if only.is_some() {
                    return Ok(rows);
                }
            }
        }
        Ok(rows)
    }
    async fn view(&self) -> Result<Value> {
        let snapshot = self.host.snapshot()?;
        let mut tickets = Vec::new();
        let mut history = self.attempts.lock().await;
        for t in snapshot.tickets.iter().rev() {
            let id = t.assignment.ticket;
            let item = history
                .entry(id)
                .or_insert_with(|| (t.revision, Vec::new()));
            if item.0 != t.revision || item.1.is_empty() {
                *item = (t.revision, self.host.attempts(id)?);
            }
            let attempts = &item.1;
            let active = snapshot
                .policy
                .project
                .as_ref()
                .is_some_and(|g| g.id == t.assignment.project);
            let stopped = matches!(t.phase, Phase::Stopped | Phase::Stopping);
            tickets.push(json!({"ticket":t,"attempts":attempts,
                "can_diff":active && attempts.iter().any(|a|a.assignment==t.assignment && a.resources.is_some()),
                "can_stop":!stopped,"can_send":active && !stopped,
                "can_retry":active && matches!(t.phase,Phase::Blocked|Phase::Failed|Phase::AwaitingReport),
                "can_answer":active && t.phase==Phase::AwaitingAnswer}));
        }
        drop(history);
        let mut permissions: Vec<_> = self
            .io
            .pending
            .lock()
            .await
            .values()
            .filter(|(_, tx)| !tx.is_closed())
            .map(|(v, _)| v.clone())
            .collect();
        permissions.sort_by(|a, b| a["permission"].as_str().cmp(&b["permission"].as_str()));
        let mut view = self.io.queue.run(store::Bridge::overview).await?;
        if let Some(gh) = &self.github {
            view["github"] = gh.health.read().await.clone();
        }
        view["tickets"] = json!(tickets);
        view["revision"] = json!(snapshot.revision);
        view["failed"] = json!(snapshot.failed_effects);
        view["pending"] = json!(snapshot.pending_effects.len());
        view["permissions"] = json!(permissions);
        view["workspace"] = json!(self.host.main_workspace());
        view["session"] = json!(self.host.main_session());
        Ok(view)
    }
}

#[derive(Default)]
struct Slot {
    settings: Settings,
    archived: Vec<transcript::Row>,
    live: Option<Live>,
    error: Option<String>,
}
impl Slot {
    async fn catalog(&self) -> Result<Vec<transcript::Row>> {
        match &self.live {
            Some(live) => live.catalog(None).await,
            None => Ok(self.archived.clone()),
        }
    }
    async fn row(&self, session: &str) -> Result<transcript::Row> {
        match &self.live {
            Some(live) => live.catalog(Some(session)).await?.pop(),
            None => self
                .archived
                .iter()
                .find(|row| row.session_id == session)
                .cloned(),
        }
        .context("unknown managed session")
    }

    async fn start(&mut self, name: &str) {
        if self.settings.enabled {
            self.error = None;
            match Live::start(name, &self.settings).await {
                Ok(live) => self.live = Some(live),
                Err(e) => self.error = Some(format!("{e:#}")),
            }
        }
    }
    async fn stop(&mut self) {
        if let Some(live) = self.live.take() {
            if let Err(e) = live.close().await {
                self.error = Some(e.to_string());
            }
        }
    }
}

type Entry = Arc<tokio::sync::RwLock<Slot>>;
pub(super) struct Manager {
    dir: PathBuf,
    slots: Mutex<BTreeMap<String, Entry>>,
}
fn valid(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'-'))
}
impl Manager {
    pub(super) async fn restore(dir: PathBuf) -> Result<Self> {
        let mut entries = tokio::fs::read_dir(&dir).await?;
        let mut slots = BTreeMap::new();
        while let Some(entry) = entries.next_entry().await? {
            let file = entry.file_name();
            let Some(name) = file
                .to_str()
                .and_then(|s| s.strip_suffix(".profile.json"))
                .filter(|n| valid(n))
            else {
                continue;
            };
            // A damaged read-only index must not take other instances offline.
            let archive = JsonFileStore
                .read_optional::<Vec<transcript::Row>>(&dir.join(format!("{name}.sessions.json")))
                .await;
            let (mut archived, error) = match archive {
                Ok(rows) => (rows.unwrap_or_default(), None),
                Err(err) => (
                    vec![],
                    Some(format!("Cannot read archived sessions: {err}")),
                ),
            };
            for row in &mut archived {
                row.offline();
            }
            let slot = Slot {
                archived,
                error,
                settings: JsonFileStore
                    .read_optional(&entry.path())
                    .await?
                    .context("missing profile")?,
                ..Default::default()
            };
            slots.insert(name.to_owned(), Arc::new(tokio::sync::RwLock::new(slot)));
        }
        // Read every profile first. Malformed data cannot strand a partially started driver.
        for (name, slot) in &slots {
            slot.write().await.start(name).await;
        }
        Ok(Self {
            dir,
            slots: Mutex::new(slots),
        })
    }
    pub(super) async fn close(&self) {
        for slot in self.slots.lock().await.values() {
            slot.write().await.stop().await;
        }
    }
    pub(super) async fn handle(&self, r: DeviceAgentRequest) -> Result<Value> {
        if matches!(r.action, Action::SessionCatalog) {
            let entries = self.slots.lock().await.clone();
            let mut rows = Vec::new();
            for slot in entries.values() {
                rows.extend(slot.read().await.catalog().await?);
            }
            return Ok(json!({"version":1,"rows":rows}));
        }
        if let Action::Watch { cursor } = &r.action {
            // Bounded long poll. Never retain the instance lock between reads.
            for _ in 0..12 {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let view = self
                    .command(DeviceAgentRequest {
                        instance: r.instance.clone(),
                        action: Action::View,
                    })
                    .await?;
                if view["cursor"] != *cursor {
                    return Ok(view);
                }
            }
            return Ok(Value::Null);
        }
        self.command(r).await
    }
    async fn command(&self, r: DeviceAgentRequest) -> Result<Value> {
        let name = r.instance;
        ensure!(
            valid(&name),
            "use a lowercase instance ID (a-z, digits, - or _)"
        );
        let path = self.dir.join(format!("{name}.profile.json"));
        let slot = {
            let mut slots = self.slots.lock().await;
            if matches!(r.action, Action::Save { .. }) {
                slots.entry(name.clone()).or_default().clone()
            } else {
                slots.get(&name).cloned().unwrap_or_default()
            }
        };
        if slot
            .read()
            .await
            .live
            .as_ref()
            .is_some_and(|l| l.job.is_finished())
        {
            let mut s = slot.write().await;
            if s.live.as_ref().is_some_and(|l| l.job.is_finished()) {
                s.error = Some("instance driver exited".into());
                s.stop().await;
            }
        }
        match r.action {
            Action::View => {}
            Action::SessionPage {
                session,
                before,
                cursor,
            } => {
                let s = slot.read().await;
                let row = s.row(&session).await?;
                let mut permissions = vec![];
                let streams = if let Some(live) = &s.live {
                    permissions = live
                        .io
                        .pending
                        .lock()
                        .await
                        .values()
                        .filter(|(v, tx)| !tx.is_closed() && v["session"] == session)
                        .map(|(v, _)| v.clone())
                        .collect::<Vec<_>>();
                    live.io.transcripts.clone()
                } else {
                    transcript::Streams::offline(
                        self.dir
                            .parent()
                            .context("invalid device root")?
                            .join("superagents")
                            .join(&name),
                    )
                };
                // Reading older journal files must not block edits to the profile.
                drop(s);
                let version = format!(
                    "{}/{:x}",
                    streams.cursor(&session)?,
                    Sha256::digest(serde_json::to_vec(&(&row, &permissions))?)
                );
                if before.is_none() && cursor.as_ref() == Some(&version) {
                    return Ok(Value::Null);
                }
                let tail = cursor
                    .as_deref()
                    .filter(|_| before.is_none())
                    .and_then(|previous| streams.tail(&session, previous));
                let mut page = match tail {
                    Some(page) => page,
                    None => streams.page(&row, before).await?,
                };
                page["cursor"] = json!(version);
                page["row"] = json!(row);
                page["permissions"] = json!(permissions);
                return Ok(page);
            }
            Action::SessionInput {
                session,
                id,
                text,
                revision,
            } => {
                let s = slot.read().await;
                let live = s.live.as_ref().context("instance offline")?;
                let row = s.row(&session).await?;
                ensure!(row.can_send, "session no longer accepts input");
                ensure!(
                    !text.trim().is_empty() && text.len() <= 65536,
                    "invalid input"
                );
                let action = if row.can_answer {
                    ensure!(revision == Some(row.revision), "stale answer");
                    Action::Answer {
                        ticket: row.ticket.context("missing ticket")?,
                        revision: row.revision,
                        text,
                    }
                } else {
                    ensure!(revision.is_none(), "question already answered");
                    Action::Send {
                        id,
                        text,
                        ticket: row.ticket,
                    }
                };
                live.apply(action).await?;
                return Ok(json!({"accepted":true}));
            }
            Action::DetectGithub { repository } => {
                use openbitfun_core::service::git::execute_git_readonly_command;
                ensure!(
                    Path::new(&repository).is_absolute()
                        && !repository.starts_with("//")
                        && !repository.starts_with(r"\")
                        && !repository.contains("://"),
                    "local Git path required"
                );
                let origin =
                    execute_git_readonly_command(&repository, &["remote", "get-url", "origin"])
                        .await?;
                return Ok(
                    json!({"name":threadport_webhooks::github::repository_name(origin.trim())?}),
                );
            }
            Action::CheckGithub {
                mut settings,
                credentials,
            } => {
                let prior = slot.read().await.settings.github.clone();
                settings
                    .github
                    .resolve(&name, &mut settings.bindings, &prior, credentials)
                    .await?;
                settings.config(&name)?;
                return Ok(json!(settings
                    .github
                    .verified
                    .context("add a GitHub binding first")?));
            }
            Action::Save {
                mut settings,
                credentials,
            } => {
                let prior = slot.read().await.settings.github.clone();
                settings
                    .github
                    .resolve(&name, &mut settings.bindings, &prior, credentials.clone())
                    .await?;
                let mut s = slot.try_write().context("instance busy")?;
                ensure!(s.settings.version == settings.version, "stale settings");
                settings.version += 1;
                settings.enabled = true;
                let cfg = settings.config(&name)?;
                managed_hooks(&cfg)?;
                if let Some(live) = &s.live {
                    let snap = live.host.snapshot()?;
                    ensure!(
                        snap.running.is_empty() && live.io.pending.lock().await.is_empty(),
                        "wait for active turns or stop them first"
                    );
                }
                if prior.verified.is_some() || settings.github.verified.is_some() {
                    settings.github.save_secrets(&name, &credentials).await?;
                }
                // Persist intent before changing the engine. A failed start is visible and editable.
                JsonFileStore.write_atomic_strict(&path, &settings).await?;
                s.stop().await;
                s.settings = settings;
                s.start(&name).await;
            }
            Action::Pause { version, paused } => {
                let mut s = slot.try_write().context("instance busy")?;
                ensure!(s.settings.version == version, "stale settings");
                let mut next = s.settings.clone();
                next.version += 1;
                next.paused = paused;
                let live = s.live.as_ref().context("instance offline")?;
                let mut policy = live.host.snapshot()?.policy;
                policy.version = next.version;
                policy.paused = paused;
                JsonFileStore.write_atomic_strict(&path, &next).await?;
                let result = live.host.submit(
                    &format!("policy/{}", next.version),
                    Command::SetPolicy(policy),
                );
                s.settings = next;
                if let Err(err) = result {
                    s.stop().await;
                    s.error = Some(err.to_string());
                }
            }
            Action::Disable { version } => {
                let mut s = slot.try_write().context("instance busy")?;
                ensure!(
                    version == s.settings.version && s.settings.enabled,
                    "stale settings"
                );
                let mut next = s.settings.clone();
                next.version += 1;
                next.enabled = false;
                let mut archived = s.catalog().await?;
                for row in &mut archived {
                    row.offline();
                }
                JsonFileStore
                    .write_atomic_strict(&self.dir.join(format!("{name}.sessions.json")), &archived)
                    .await?;
                s.archived = archived;
                JsonFileStore.write_atomic_strict(&path, &next).await?;
                s.settings = next;
                s.error = None;
                s.stop().await;
            }
            action => {
                let s = slot.read().await;
                let live = s.live.as_ref().context("instance offline")?;
                if let Some(v) = live.apply(action).await? {
                    return Ok(v);
                }
            }
        }
        let names = self.slots.lock().await.keys().cloned().collect::<Vec<_>>();
        let s = slot.read().await;
        let live = match &s.live {
            Some(live) => Some(live.view().await?),
            None => None,
        };
        let templates = ["github", "feishu"].map(|connection| Binding::<String> {
            id: String::new(),
            connection: connection.into(),
            path: vec![],
            actors: vec![],
            target: format!("superagent:{name}"),
            enabled: true,
            reply: connection == "github",
            require_addressed: false,
        });
        let mut view = json!({"templates":templates,"instance":name,"instances":names,"settings":s.settings,"error":s.error,"live":live,
            "capabilities":{"version":1,"managed_sessions":true,"local_git":true,"remote_workspace":false,"detached_worker":false}});
        view["cursor"] = json!(format!("{:x}", Sha256::digest(serde_json::to_vec(&view)?)));
        Ok(view)
    }
}

#[cfg(test)]
#[test]
fn invalid_grants_and_remote_targets_fail_closed() {
    for repository in [
        "ssh://host/repo",
        "docker://host/repo",
        "//host/repo",
        "relative",
    ] {
        let settings = Settings {
            repository: repository.into(),
            ..Default::default()
        };
        assert!(settings.config("default").is_err());
    }
    assert!(serde_json::from_value::<DeviceAgentRequest>(
        json!({"action":"send","id":"i","text":"x","target":"detached"})
    )
    .is_err());
    let settings = Settings {
        project_actors: "github:1".into(),
        ..Default::default()
    };
    assert!(settings.config("default").is_err());
    let settings = Settings {
        bindings: vec![Binding {
            id: "test".into(),
            connection: "device".into(),
            path: vec!["owner".into()],
            actors: vec!["owner".into()],
            target: "superagent:default".into(),
            enabled: true,
            reply: true,
            require_addressed: true,
        }],
        ..Default::default()
    };
    assert!(settings.config("default").is_err());
}

#[cfg(test)]
pub(super) async fn exercise() -> Result<()> {
    use crate::tests::{config, Script};
    use openbitfun_services_core::process_manager::create_command;
    use std::sync::atomic::Ordering;
    let dir = tempfile::tempdir()?;
    let repo = config(&dir)?.repositories["demo"].clone();
    for args in [
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/fixture/sample.git",
        ][..],
        &["config", "user.name", "Fixture"],
        &["config", "user.email", "fixture@example.test"],
    ] {
        ensure!(
            create_command("git")
                .current_dir(&repo)
                .args(args)
                .status()?
                .success(),
            "fixture Git command failed"
        );
    }
    let settings = Settings {
        enabled: true,
        version: 1,
        github: serde_json::from_value(json!({"mode":"poll","source":"agent","seconds":60,
            "verified":{"account":{"login":"bot","id":999},"repositories":{"fixture/sample":{"id":42,"full_name":"fixture/sample","default_branch":"main","push":true}},
                "members":{"alice":{"login":"alice","id":8}}}}))?,
        project_actors: "alice".into(),
        bindings: vec![Binding {
            id: "gh".into(),
            connection: "github".into(),
            actors: vec!["alice".into()],
            path: vec!["fixture/sample".into()],
            target: "superagent:default".into(),
            enabled: true,
            require_addressed: false,
            reply: false,
        }],
        allow_write: true,
        repository: repo.to_string_lossy().into_owned(),
        ..Default::default()
    };
    let mut cfg = settings.config("default")?;
    assert_eq!(cfg.bindings[0].path, ["42"]);
    assert_eq!(cfg.bindings[0].actors, ["8"]);
    assert_eq!(settings.github.member(" @Alice ")?, "8");
    assert!(settings.github.member("8").is_err());
    let mut wrong = settings.clone();
    wrong.bindings[0].actors = vec!["bob".into()];
    assert!(wrong.config("default").is_err());
    let mut wrong = settings.clone();
    wrong.bindings[0].path = vec!["fixture/another".into()];
    assert!(wrong.config("default").is_err());
    let mut wrong = settings.clone();
    wrong.project_actors = "mallory".into();
    assert!(wrong.config("default").is_err());
    let profiles = dir.path().join("device-agents");
    tokio::fs::create_dir_all(&profiles).await?;
    cfg.state_root = Some(dir.path().join("superagents"));
    let main = Arc::new(Script {
        write: true,
        ..Default::default()
    });
    let worker = Arc::new(Script {
        write: true,
        ..Default::default()
    });
    let service =
        Service::open_models(&cfg, main.clone(), worker.clone(), None, vec![], true).await?;
    let stop = CancellationToken::new();
    let host = service.host.clone();
    let io = service.io.clone();
    let mut hooks = Hooks::configured(&[])?;
    hooks.senders.push(("device", Arc::new(LocalSender)));
    github::exercise_intake(&settings.github, &cfg, &service.io.queue).await?;
    let job = tokio::spawn(service.serve(hooks, None, stop.clone()));
    let live = Live {
        github: None,
        attempts: Default::default(),
        host: host.clone(),
        io: io.clone(),
        stop,
        job,
    };
    let manager = Manager::restore(profiles.clone()).await?;
    manager.slots.lock().await.insert(
        "default".into(),
        Arc::new(tokio::sync::RwLock::new(Slot {
            settings,
            live: Some(live),
            archived: vec![],
            error: None,
        })),
    );
    let request = |action| {
        manager.handle(DeviceAgentRequest {
            instance: default_instance(),
            action,
        })
    };
    let main_id = host.main_session().to_string();
    let page = |id: &str| Action::SessionPage {
        session: id.into(),
        cursor: None,
        before: None,
    };
    assert!(request(page("../default")).await.is_err());
    assert_eq!(request(page(&main_id)).await?["turns"], json!([]));
    request(Action::Pause {
        version: 1,
        paused: true,
    })
    .await?;
    assert!(request(Action::Pause {
        version: 1,
        paused: false
    })
    .await
    .is_err());
    for _ in 0..2 {
        request(Action::SessionInput {
            session: main_id.clone(),
            id: "owner-message".into(),
            text: "create the file".into(),
            revision: None,
        })
        .await?;
    }
    assert_eq!(main.calls.load(Ordering::SeqCst), 0);
    request(Action::Pause {
        version: 2,
        paused: false,
    })
    .await?;
    while worker.workers.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let v = tokio::time::timeout(Duration::from_secs(2), request(Action::View)).await??;
    assert_eq!(main.workers.load(Ordering::SeqCst), 0);
    assert_eq!(v["live"]["tickets"].as_array().unwrap().len(), 1);
    let ticket = host.snapshot()?.tickets[0].assignment.ticket;
    assert_eq!(
        v["live"]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "device:owner")
            .count(),
        1
    );
    let catalog = request(Action::SessionCatalog).await?;
    assert_eq!(catalog["rows"][0]["sessionId"], main_id);
    assert_ne!(
        catalog["rows"][0]["workspaceId"],
        catalog["rows"][1]["workspaceId"]
    );
    assert_eq!(catalog["rows"][1]["running"], true);
    let worker_id = catalog["rows"][1]["sessionId"].as_str().unwrap();
    let active = request(page(worker_id)).await?;
    assert_eq!(active["turns"][0]["status"], "active");
    assert!(active["turns"][0]["user"]["text"]
        .as_str()
        .unwrap()
        .contains("add file"));
    assert!(request(Action::SessionPage {
        session: worker_id.into(),
        before: None,
        cursor: Some(active["cursor"].as_str().unwrap().into())
    })
    .await?
    .is_null());
    worker.resume.notify_one();
    let id = loop {
        let state = request(Action::View).await?;
        if let Some(id) = state["live"]["permissions"][0]["permission"].as_str() {
            break id.to_owned();
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let update = request(Action::SessionPage {
        session: worker_id.into(),
        before: None,
        cursor: Some(active["cursor"].as_str().unwrap().into()),
    })
    .await?;
    assert_eq!(update["tail"]["turnId"], active["turns"][0]["turnId"]);
    assert!(update.get("turns").is_none());
    let waiting = request(page(worker_id)).await?;
    assert_eq!(waiting["permissions"][0]["permission"], id);
    assert!(waiting["turns"][0]["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|i| i["tool"]["name"] == "Write"));
    assert_eq!(request(page(&main_id)).await?["permissions"], json!([]));
    assert!(request(Action::Permit {
        id: "other".into(),
        approve: true
    })
    .await
    .is_err());
    request(Action::Permit {
        id: id.clone(),
        approve: true,
    })
    .await?;
    assert!(request(Action::Permit { id, approve: true }).await.is_err());
    loop {
        let state = request(Action::View).await?;
        if state["live"]["messages"][0]["text"] == "completed" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let worker_history = request(page(worker_id)).await?;
    assert_eq!(worker_history["turns"][0]["status"], "done");
    assert!(worker_history["turns"][0]["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|i| i["tool"]["name"] == "AssignmentReport"));
    let history = request(page(&main_id)).await?;
    assert_eq!(history["turns"][0]["user"]["text"], "create the file");
    assert!(history["turns"][1]["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|i| i["text"] == "completed"));
    let older = request(Action::SessionPage {
        session: main_id.clone(),
        before: Some(history["turns"][1]["turnIndex"].as_u64().unwrap() as usize),
        cursor: None,
    })
    .await?;
    assert_eq!(older["turns"], json!([history["turns"][0]]));
    assert_eq!(older["earlier"], false);
    let diff = request(Action::Diff { ticket }).await?;
    assert_eq!(
        diff["can_publish"], false,
        "a disconnected account cannot publish"
    );
    assert!(diff["patch"].as_str().unwrap().contains("+new file"));
    let (_, tree) = host
        .verified_worktree(&host.snapshot()?.tickets[0].assignment)
        .await?;
    assert!(!repo.join("new.txt").exists());
    assert!(create_command("git")
        .current_dir(&tree)
        .args(["diff", "--cached", "--quiet"])
        .status()?
        .success());

    let revision = diff["revision"].as_u64().unwrap();
    let digest = diff["digest"].as_str().unwrap();
    let err = request(Action::Publish {
        ticket,
        revision,
        digest: digest.into(),
    })
    .await
    .unwrap_err();
    assert!(err.to_string().contains("GitHub connection required"));
    delivery::exercise(&host, &io.queue, ticket, revision, digest, dir.path()).await?;
    request(Action::Pause {
        version: 3,
        paused: true,
    })
    .await?;
    let mut review = crate::tests::event("inline", "9");
    review.path.push("777".into());
    review.addressed = false;
    review.text = "please revise the added file".into();
    io.queue.ingest(review.clone()).await?;
    loop {
        let state = host.snapshot()?;
        if state.tickets[0].pending > 0 {
            assert_eq!(state.tickets.len(), 1);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    request(Action::Stop { ticket }).await?;
    assert!(request(Action::SessionInput {
        session: worker_id.into(),
        id: "late-worker".into(),
        text: "late".into(),
        revision: None,
    })
    .await
    .is_err());
    assert!(request(Action::Send {
        id: "late".into(),
        text: "late".into(),
        ticket: Some(ticket)
    })
    .await
    .is_err());
    review.id = "late-inline".into();
    io.queue.ingest(review).await?;
    io.queue.accept_one(&host).await?;
    request(Action::Disable { version: 4 }).await?;
    let restored = Manager::restore(profiles).await?;
    let offline = restored
        .handle(DeviceAgentRequest {
            instance: "default".into(),
            action: page(&main_id),
        })
        .await?;
    assert_eq!(offline["row"]["canSend"], false);
    assert_eq!(offline["turns"], history["turns"]);
    assert!(restored
        .handle(DeviceAgentRequest {
            instance: "default".into(),
            action: Action::SessionInput {
                session: main_id.clone(),
                id: "offline".into(),
                text: "offline".into(),
                revision: None,
            },
        })
        .await
        .is_err());
    let v = restored
        .handle(serde_json::from_value(json!({"action":"view"}))?)
        .await?;
    assert_eq!(v["settings"]["enabled"], false);
    assert_eq!(v["settings"]["version"], 5);
    Ok(())
}

/// Read-only provider check. The instance has no driver, sender or model.
#[tokio::test]
#[ignore = "requires gh-agent or gh, OBF_TEST_GITHUB_REPOSITORY and OBF_TEST_GITHUB_MEMBER"]
async fn github_poll_probe() -> Result<()> {
    openbitfun_services_core::tls_provider::ensure_ring_crypto_provider();
    let dir = tempfile::tempdir()?;
    let manager = Manager::restore(dir.path().to_owned()).await?;
    let settings = Settings {
        bindings: vec![Binding {
            id: "probe".into(),
            connection: "github".into(),
            actors: vec![std::env::var("OBF_TEST_GITHUB_MEMBER")?],
            path: vec![std::env::var("OBF_TEST_GITHUB_REPOSITORY")?],
            target: "superagent:default".into(),
            enabled: true,
            require_addressed: true,
            reply: false,
        }],
        ..Default::default()
    };
    let verified = manager
        .handle(serde_json::from_value(json!({
            "action":"check_github","settings":settings
        }))?)
        .await?;
    assert!(verified["account"]["login"].is_string());
    assert!(!dir.path().join("default.profile.json").exists());
    let mut resolved = settings;
    resolved.github.verified = Some(serde_json::from_value(verified)?);
    resolved.bindings[0].path[0] = resolved
        .github
        .verified
        .as_ref()
        .unwrap()
        .repositories
        .values()
        .next()
        .unwrap()
        .full_name
        .clone();
    let cfg = resolved.config("default")?;
    let mut hooks = managed_hooks(&cfg)?;
    let connection = resolved.github.attach(&cfg, &mut hooks).await?.unwrap();
    assert!(hooks.senders.is_empty() && hooks.github.is_none());
    let queue = Queue::open(dir.path(), "default")?;
    let stop = CancellationToken::new();
    let job = tokio::spawn(connection.clone().run(queue, stop.clone()));
    let result = tokio::time::timeout(Duration::from_secs(90), async {
        loop {
            let health = connection.health.read().await.clone();
            if health["state"] != "starting" {
                break health;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    stop.cancel();
    job.await??;
    let health = result?;
    ensure!(health["state"] == "ready", "{health}");
    Ok(())
}
