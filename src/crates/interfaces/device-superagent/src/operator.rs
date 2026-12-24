//! Only an authenticated operator can approve a concrete file request. Never interpret
//! external mentions, replies or model text as host commands.
use super::*;
use engine::{Claim, Command, Outcome, Run};
use openbitfun_agent::PermissionRequest;
use std::{collections::HashMap, io::BufRead};
use tokio::sync::{oneshot, Mutex};

pub(crate) struct LocalIo {
    pub work_root: Option<PathBuf>,
    pub models: Option<(String, String)>,
    pub github: std::sync::OnceLock<Arc<dyn delivery::Platform>>,
    pub queue: Queue,
    pub readers: std::sync::OnceLock<Vec<Arc<dyn store::SourceReader>>>,
    pub transcripts: transcript::Streams,
    pub interactive: bool,
    pub console_enabled: bool,
    pub pending: Mutex<HashMap<String, (serde_json::Value, oneshot::Sender<bool>)>>,
}

#[async_trait]
impl InstanceIo for LocalIo {
    fn work_root(&self) -> Option<&Path> {
        self.work_root.as_deref()
    }
    fn product_model(&self, worker: bool) -> Option<&str> {
        self.models.as_ref().map(|(main, other)| {
            if worker && !other.trim().is_empty() {
                other.as_str()
            } else {
                main.as_str()
            }
        })
    }
    async fn request_evaluation(
        &self,
        host: &InstanceHost,
        turn: &str,
        text: String,
    ) -> Result<()> {
        use sha2::{Digest, Sha256};
        let id = Sha256::digest(serde_json::to_vec(&(host.main_session(), turn))?);
        self.send_owner_message(host, format!("dialog-{id:x}"), text, None)
            .await
    }
    async fn transcript_page(
        &self,
        instance: &str,
        attempt: &engine::Attempt,
        before: Option<usize>,
    ) -> Result<serde_json::Value> {
        let res = attempt
            .resources
            .as_ref()
            .context("attempt has no worker session")?;
        let mut row = transcript::Row::new(
            instance,
            res.session.clone(),
            res.workspace.as_ref().context("missing workspace")?.into(),
        )?;
        row.product = true;
        let page = transcript::product_page(&row, before, None).await?;
        let turn = page["turns"]
            .as_array()
            .and_then(|ts| ts.first())
            .context("no earlier worker turn")?;
        Ok(
            serde_json::json!({"turn":turn,"next_before":if page["earlier"]==true {turn["turnIndex"].clone()}else{serde_json::Value::Null}}),
        )
    }
    fn github_account(&self) -> Option<String> {
        self.github
            .get()
            .map(|platform| platform.bot().account.login)
    }
    async fn worker_shell(
        &self,
        host: &InstanceHost,
        assignment: &engine::Assignment,
        path: &Path,
    ) -> Result<Option<openbitfun_core::superagent::WorkerShell>> {
        let shell = worker_shell::prepare(
            host,
            assignment,
            path,
            self.github.get().map(Arc::as_ref),
            &self.queue,
        )
        .await?;
        Ok(Some(shell))
    }
    async fn link_worker_pr(
        &self,
        host: &InstanceHost,
        run: &Run,
        binding: &openbitfun_core::superagent::WorkerGitHub,
        number: u64,
        repository: Option<&str>,
    ) -> Result<String> {
        let gh = self.github.get().context("GitHub connection required")?;
        delivery::link_worker_pr(
            host,
            &self.queue,
            gh.as_ref(),
            run,
            binding,
            number,
            repository,
        )
        .await
    }
    fn has_source_reader(&self) -> bool {
        self.readers.get().is_some_and(|r| !r.is_empty())
    }
    async fn source_page(
        &self,
        delivery: &str,
        page: Option<u32>,
        refresh: bool,
    ) -> Result<Option<serde_json::Value>> {
        let Some(readers) = self.readers.get() else {
            return Ok(None);
        };
        self.queue
            .source_page(delivery, readers, page, refresh)
            .await
    }
    fn observe_turn(
        &self,
        session: &str,
        turn: &str,
        effect: &engine::Effect,
    ) -> Option<Box<dyn openbitfun_core::superagent::TurnObserver>> {
        self.transcripts.begin(session, turn, effect)
    }
    async fn approve_tests(&self, run: &Run, req: &PermissionRequest) -> bool {
        if self.console_enabled {
            eprintln!("RunTests executes repository code as your OS user outside a sandbox. Approve only trusted code.");
        }
        self.approve_file(run, req).await
    }
    async fn approve_file(&self, run: &Run, req: &PermissionRequest) -> bool {
        if !self.interactive {
            return false;
        }
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.pending.lock().await;
            pending.retain(|_, (_, sender)| !sender.is_closed());
            let details = serde_json::json!({"permission":req.request_id,"ticket":run.assignment.ticket,"session":run.session,
            "action":req.action,"resources":req.resources,"details":req.display_metadata});
            if self.console_enabled {
                eprintln!("{details}");
            }
            pending.insert(req.request_id.clone(), (details, tx));
        }
        let approved = matches!(
            tokio::time::timeout(Duration::from_secs(120), rx).await,
            Ok(Ok(true))
        );
        self.pending.lock().await.remove(&req.request_id);
        approved
    }

    async fn reply(&self, c: &Claim) -> Outcome {
        let c = c.clone();
        self.queue
            .run(move |b| b.observe_reply(&c))
            .await
            .unwrap_or_else(|error| {
                eprintln!("Cannot inspect channel handoff: {error}");
                Outcome::Unknown {
                    inspect_after: 5000,
                }
            })
    }
}

impl LocalIo {
    pub(super) async fn send_owner_message(
        &self,
        host: &InstanceHost,
        id: String,
        text: String,
        ticket: Option<u64>,
    ) -> Result<()> {
        use engine::Phase;
        let queue = &self.queue;
        ensure!(
            !text.trim().is_empty() && text.len() <= 65536 && !id.is_empty() && id.len() <= 128,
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
                        && snapshot.policy.grant(&t.assignment.project).is_some()),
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
        Ok(())
    }

    async fn command(&self, host: &InstanceHost, line: &str) -> Result<()> {
        let args = line.split_whitespace().collect::<Vec<_>>();
        const USAGE: &str = concat!(
            "Expected reload, status, skip DELIVERY, stop TICKET, ",
            "approve ID, reject ID, sent ID RECEIPT, or not-sent ID"
        );
        match args.as_slice() {
            ["approve" | "reject", key] => {
                let (_, tx) = self
                    .pending
                    .lock()
                    .await
                    .remove(*key)
                    .context("unknown permission")?;
                tx.send(args[0] == "approve")
                    .map_err(|_| anyhow!("permission expired"))?;
            }
            ["status"] => {
                let channels = self.queue.run(|b| b.diagnostics()).await?;
                eprintln!(
                    "{}",
                    serde_json::json!({
                        "instance":host.snapshot()?,
                        "main_session":host.main_session(),
                        "workspace":host.main_workspace(),
                        "channels":channels
                    })
                );
            }
            ["skip", id] => {
                let id = id.to_string();
                self.queue.run(move |b| b.skip_ordinary(&id)).await?;
            }
            ["stop", id] => {
                host.submit(
                    &format!("stop/{id}"),
                    Command::Stop {
                        ticket: id.parse()?,
                    },
                )?;
            }
            ["sent", id, receipt] => {
                self.resolve(id, threadport::Outcome::Sent(receipt.to_string()))
                    .await?
            }
            ["not-sent", id] => self.resolve(id, threadport::Outcome::Retryable).await?,
            _ => anyhow::bail!(USAGE),
        }
        Ok(())
    }
    pub(crate) async fn resolve(&self, id: &str, outcome: threadport::Outcome) -> Result<()> {
        let id = id.to_owned();
        self.queue
            .run(move |b| Ok(b.queue.reconcile(&id, outcome, store::now(), 1)?))
            .await
    }
    pub(crate) async fn console(
        &self,
        host: InstanceHost,
        stop: CancellationToken,
        config: Config,
        path: PathBuf,
    ) -> Result<()> {
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        // Never block an executor worker or shutdown on a terminal read.
        std::thread::spawn(move || {
            for line in std::io::stdin()
                .lock()
                .lines()
                .map_while(std::result::Result::ok)
            {
                if tx.blocking_send(line).is_err() {
                    break;
                }
            }
        });
        loop {
            let line = tokio::select! {
                _ = stop.cancelled() => break,
                line = rx.recv() => line,
            };
            let Some(line) = line else {
                stop.cancel();
                break;
            };
            if line.trim() == "reload" {
                match config.reload_bindings(&path).await {
                    Ok(rules) => {
                        // Fail closed on a partial cross-database reconfiguration.
                        self.queue.configure(&host, rules).await?;
                        eprintln!("Channel bindings reloaded");
                    }
                    Err(e) => eprintln!("Keeping previous bindings: {e}"),
                }
            } else if let Err(e) = self.command(&host, &line).await {
                eprintln!("{e}");
            }
        }
        Ok(())
    }
}
