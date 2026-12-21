//! Only an authenticated operator can approve a concrete file request. Never interpret
//! external mentions, replies or model text as host commands.
use super::*;
use engine::{Claim, Command, Outcome, Run};
use openbitfun_agent::PermissionRequest;
use std::{collections::HashMap, io::BufRead};
use tokio::sync::{oneshot, Mutex};

pub(crate) struct LocalIo {
    pub queue: Queue,
    pub readers: std::sync::OnceLock<Vec<Arc<dyn store::SourceReader>>>,
    pub transcripts: transcript::Streams,
    pub interactive: bool,
    pub console_enabled: bool,
    pub pending: Mutex<HashMap<String, (serde_json::Value, oneshot::Sender<bool>)>>,
}

#[async_trait]
impl InstanceIo for LocalIo {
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
    ) -> Option<Box<dyn openbitfun_core::project_agent::TurnObserver>> {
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
