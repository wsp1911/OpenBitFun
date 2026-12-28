//! Threadport owns routing, source addresses and platform receipts. This journal
//! stores only the handoffs between two independently durable owners.
use super::*;
use engine::{Claim, Command, Effect, Incoming, Mode, Outcome, Receipt};
use rusqlite::{params, Connection, OptionalExtension};
use std::sync::Mutex;
use threadport::{Binding, Event};
use threadport_sqlite::{Admission, Store, Work};

#[derive(Clone)]
pub(crate) struct Queue(Arc<Mutex<Bridge>>);

pub(crate) struct Bridge {
    pub queue: Store,
    pub(crate) journal: Connection,
    target: String,
    github_epoch: i64,
    _owner: std::fs::File,
}

// The ID includes the resolved numeric GitHub repository and full binding path.
// Never derive it from task text, a checkout, or a model-selected remote.
pub(crate) fn binding_target(b: &Binding) -> Result<String> {
    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(serde_json::to_vec(&(&b.id, &b.connection, &b.path))?);
    Ok(if b.connection == "github" {
        format!(
            "github:{}:{hash:x}",
            b.path.first().context("missing repository")?
        )
    } else {
        format!("{}:{hash:x}", b.connection)
    })
}

fn work_target(w: &Work, s: &engine::Snapshot) -> Result<Option<String>> {
    let (_, bound): (String, Option<String>) = serde_json::from_str(&w.binding)?;
    if w.event.connection == "device" {
        if let Some(id) = w
            .event
            .path
            .get(1)
            .and_then(|v| v.strip_prefix("ticket-"))
            .and_then(|id| id.parse::<u64>().ok())
        {
            let t = s
                .tickets
                .iter()
                .find(|t| t.assignment.ticket == id)
                .context("unknown owner ticket")?;
            if s.policy
                .targets
                .iter()
                .any(|g| g.id == t.assignment.project)
            {
                return Ok(Some(t.assignment.project.clone()));
            }
        }
        return Ok(None);
    }
    // Unmatched external rules remain chat-only. Empty IDs are invalid in
    // engine policy, so no configured named grant can match this sentinel.
    if !s.policy.targets.is_empty() {
        return Ok(Some(bound.unwrap_or_default()));
    }
    Ok(None)
}

pub(crate) fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

pub(crate) fn thread(connection: &str, path: &[String]) -> Result<String> {
    Ok(serde_json::to_string(&(connection, path))?)
}

fn receipt(id: &str) -> String {
    format!("accepted/{id}")
}

impl Queue {
    pub(crate) fn open(root: &Path, instance: &str) -> Result<Self> {
        let owner = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(root.join("channels.lock"))?;
        fs2::FileExt::try_lock_exclusive(&owner).context("channel host already running")?;
        let journal_path = root.join("handoffs.sqlite");
        let queue_path = root.join("threadport.sqlite");
        ensure!(
            journal_path.exists() == queue_path.exists(),
            "incomplete channel state"
        );
        let initialized = root.join("binding.json").exists();
        if initialized || journal_path.exists() {
            ensure!(
                journal_path.metadata()?.len() > 0 && queue_path.metadata()?.len() > 0,
                "missing channel state"
            );
        }
        let queue = Store::open(queue_path)?;
        let journal = Connection::open(journal_path)?;
        journal.execute_batch(include_str!("handoffs.sql"))?;
        let target = format!("superagent:{instance}");
        journal.execute(
            "INSERT OR IGNORE INTO owner(id,target) VALUES(1,?)",
            [&target],
        )?;
        let previous: String =
            journal.query_row("SELECT target FROM owner WHERE id=1", [], |r| r.get(0))?;
        ensure!(
            previous == target,
            "channel database belongs to a different instance"
        );
        if !initialized {
            let active: bool = journal.query_row(
                "SELECT EXISTS(SELECT 1 FROM agent_inputs) OR EXISTS(SELECT 1 FROM ordinary)",
                [],
                |r| r.get(0),
            )?;
            ensure!(!active, "missing instance state");
        }
        journal.execute(
            "UPDATE ordinary SET state='uncertain' WHERE state='running'",
            [],
        )?;
        Ok(Self(Arc::new(Mutex::new(Bridge {
            queue,
            journal,
            target,
            github_epoch: 0,
            _owner: owner,
        }))))
    }
    pub(crate) async fn github_thread(&self, repo: String, number: u64) -> Result<String> {
        self.run(move |b| b.origin("github", &[repo, number.to_string()]))
            .await
    }

    pub(crate) async fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Bridge) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let inner = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let mut b = inner
                .lock()
                .map_err(|_| anyhow!("channel queue unavailable"))?;
            f(&mut b)
        })
        .await?
    }
    pub(crate) async fn ingest(&self, event: Event) -> Result<Admission> {
        self.run(move |b| Ok(b.queue.ingest(&event)?)).await
    }
    // Full group access also delivers unrelated conversations. Discard those
    // before recording their text. Ordinary session bindings keep their own
    // mention policy. Threadport still evaluates the original event on ingest.
    pub(crate) async fn ingest_channel(&self, event: Event) -> Result<()> {
        self.run(move |b| {
            if event.connection == "feishu" && !event.addressed {
                let rules = b.queue.bindings()?;
                if threadport::route(&event, &rules).is_ok_and(|rule| rule.target == b.target) {
                    let origin = thread(&event.connection, &event.path)?;
                    if event.path.get(1) == Some(&event.id) || !b.known_thread(&origin)? {
                        return Ok(());
                    }
                }
            }
            b.queue.ingest(&event)?;
            Ok(())
        })
        .await
    }

    pub(crate) async fn configure(&self, host: &InstanceHost, rules: Vec<Binding>) -> Result<()> {
        let host = host.clone();
        self.run(move |b| b.configure(&host, rules)).await
    }
    pub(crate) async fn accept_one(&self, host: &InstanceHost) -> Result<bool> {
        let host = host.clone();
        self.run(move |b| b.accept_one(&host)).await
    }
}

impl Bridge {
    fn accept_one(&mut self, host: &InstanceHost) -> Result<bool> {
        let Some(work) = self.queue.claim(now(), 30)? else {
            return Ok(false);
        };
        if work.target == self.target {
            if self.operator_query(host, &work)? {
                return Ok(true);
            }
            if let Err(error) = self.stage(host, &work) {
                match error.downcast_ref::<engine::Error>() {
                    Some(
                        engine::Error::Forbidden
                        | engine::Error::Invalid(_)
                        | engine::Error::Stale
                        | engine::Error::Conflict,
                    ) => {
                        self.queue.fail(&work, now())?;
                        eprintln!("Instance rejected delivery {}", work.id);
                        return Ok(true);
                    }
                    _ => return Err(error),
                }
            }
        } else {
            ensure!(work.target.starts_with("session:"), "unrecognized target");
            self.journal.execute(
                "INSERT OR IGNORE INTO ordinary(delivery,target,body,can_reply) VALUES(?,?,?,?)",
                params![work.id, work.target, work.event.text, work.can_reply],
            )?;
        }
        match self.queue.complete(&work, now(), &receipt(&work.id), None) {
            Err(threadport_sqlite::Error::Stale) => return Ok(true),
            other => {
                other?;
            }
        }
        if work.target == self.target {
            self.sync(host, &work.id)?;
        }
        Ok(true)
    }

    // A connector can ask about its own conversation. It never receives
    // operator authority, even when an external actor also has a project grant.
    fn operator_query(&mut self, host: &InstanceHost, w: &Work) -> Result<bool> {
        let e = &w.event;
        if !e.addressed || e.connection == "device" {
            return Ok(false);
        }
        let mut words = e.text.split_whitespace().peekable();
        if words.peek().is_some_and(|s| s.starts_with('@')) {
            words.next();
        }
        if words.next() != Some("/agent") {
            return Ok(false);
        }
        let s = host.snapshot()?;
        let actor = format!("{}:{}", e.connection, e.actor);
        if !s.policy.actors.contains(&actor) || !w.can_reply {
            self.queue.fail(w, now())?;
            return Ok(true);
        }
        let target = work_target(w, &s)?;
        let origin = self.origin(&e.connection, &e.path)?;
        let message = if words.next() == Some("status") && words.next().is_none() {
            let ticket: Option<u64> = self
                .journal
                .query_row(
                    "SELECT m.ticket FROM messages m JOIN agent_inputs a USING(delivery)
                 WHERE m.origin=? AND m.role=? AND m.ticket IS NOT NULL
                 AND a.revoked=0 ORDER BY m.seq DESC LIMIT 1",
                    params![origin, actor],
                    |r| r.get(0),
                )
                .optional()?;
            let current = s.tickets.iter().find(|t| {
                Some(t.assignment.ticket) == ticket
                    && s.policy
                        .grant_for(&actor, target.as_deref())
                        .is_some_and(|g| g.id == t.assignment.project && g.actors.contains(&actor))
            });
            match current {
                Some(t) => format!("Task #{} · {:?} · revision {}", t.assignment.ticket, t.phase, t.revision),
                None => "No confirmed task for your messages in this thread. Check the device SuperAgent panel.".into(),
            }
        } else {
            "Operator actions are unavailable in chat. Open the device SuperAgent panel. Use /agent status to check this thread.".into()
        };
        // Persist before acknowledging. Recovery flushes only a confirmed delivery.
        self.intent(&w.id, "control", &message, None)?;
        if e.connection == "feishu" {
            self.journal.execute(
                "UPDATE messages SET origin=? WHERE delivery=? AND role='main/control'",
                params![origin, w.id],
            )?;
        }
        self.queue.complete(w, now(), &receipt(&w.id), None)?;
        Ok(true)
    }

    // A ticket can accept follow-ups even if no answer has been posted yet.
    fn known_thread(&self, origin: &str) -> Result<bool> {
        let mut stmt = self
            .journal
            .prepare("SELECT delivery FROM messages WHERE origin=? ORDER BY seq DESC")?;
        let mut rows = stmt.query([origin])?;
        while let Some(row) = rows.next()? {
            if self.allowed(&row.get::<_, String>(0)?)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    // Feishu keeps the same root ID when replying to a reply. The origin
    // includes the connection and chat, and source identities are pinned.
    // A queued answer or an inbound mention alone is not participation.
    fn replied_in_thread(&self, origin: &str) -> Result<bool> {
        let mut stmt = self.journal.prepare(
            "SELECT m.delivery, r.outbox FROM messages m JOIN reports r USING(delivery)
             WHERE m.origin=? AND r.outbox IS NOT NULL ORDER BY m.seq DESC",
        )?;
        let mut rows = stmt.query([origin])?;
        while let Some(row) = rows.next()? {
            let status = self.queue.send_status(&row.get::<_, String>(1)?)?;
            if status.state == "sent"
                && status.receipt.is_some()
                && self.allowed(&row.get::<_, String>(0)?)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(crate) fn stage(&mut self, host: &InstanceHost, w: &Work) -> Result<()> {
        ensure!(w.target == self.target, "delivery target mismatch");
        let e = &w.event;
        let actor = format!("{}:{}", e.connection, e.actor);
        // An idempotent Receive can replay its old receipt even after revocation.
        let withdrawn: bool = self.journal.query_row(
            "SELECT EXISTS(SELECT 1 FROM agent_inputs WHERE delivery=? AND revoked=1)",
            [&w.id],
            |r| r.get(0),
        )?;
        let snapshot = host.snapshot()?;
        if withdrawn || !snapshot.policy.actors.contains(&actor) {
            return Err(engine::Error::Forbidden.into());
        }
        let target = work_target(w, &snapshot)?;
        if e.connection == "github" && e.path.len() >= 2 {
            let linked: Option<u64> = self
                .journal
                .query_row(
                    "SELECT ticket FROM active_deliveries WHERE repository=? AND number=?",
                    params![e.path[0], e.path[1]],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(ticket) = linked {
                if !snapshot.tickets.iter().any(|t| {
                    t.assignment.ticket == ticket
                        && !matches!(t.phase, engine::Phase::Stopping | engine::Phase::Stopped)
                        && snapshot
                            .policy
                            .grant_for(&actor, target.as_deref())
                            .is_some_and(|g| {
                                g.id == t.assignment.project && g.actors.contains(&actor)
                            })
                }) {
                    return Err(engine::Error::Forbidden.into());
                }
                host.submit(
                    &format!("review/{}", w.id),
                    Command::Link {
                        thread: self.origin(&e.connection, &e.path)?,
                        ticket,
                    },
                )?;
            }
        }
        let origin = self.origin(&e.connection, &e.path)?;
        // Only extend the engine's wake decision after the raw event passed
        // routing. A strict binding or a queued event revoked on reconfigure
        // cannot become an implicit mention. Ticket routing still wins.
        let addressed = e.addressed
            || (e.connection == "feishu"
                && e.path.get(1).is_some_and(|root| root != &e.id)
                && self.replied_in_thread(&origin)?);
        let request = Incoming {
            target,
            delivery: w.id.clone(),
            thread: origin.clone(),
            actor: actor.clone(),
            text: e.text.clone(),
            addressed,
            can_reply: w.can_reply,
        };
        // A crash can leave this exact delivery staged with its original
        // reply permission. Complete the handoff without rewriting that input.
        if !snapshot.staged.contains(&w.id) {
            let ack = host.submit(&format!("stage/{}", w.id), Command::Receive(request))?;
            ensure!(ack == Receipt::Staged, "unexpected instance receipt");
        }
        self.journal.execute(
            "INSERT OR IGNORE INTO agent_inputs(delivery,actor,can_reply) VALUES(?,?,?)",
            params![w.id, actor, w.can_reply],
        )?;
        self.journal.execute(
            "INSERT OR IGNORE INTO messages(delivery,role,body,origin) VALUES(?,?,?,?)",
            params![w.id, actor, e.text, origin],
        )?;
        Ok(())
    }

    fn sync(&self, host: &InstanceHost, id: &str) -> Result<()> {
        let status = self.queue.delivery_status(id)?;
        if status.revoked || status.state == "failed" {
            host.submit(
                &format!("revoke/{id}"),
                Command::Revoke {
                    delivery: id.into(),
                },
            )?;
            self.journal
                .execute("UPDATE agent_inputs SET revoked=1 WHERE delivery=?", [id])?;
        } else if status.state == "done" {
            ensure!(
                status.receipt == Some(receipt(id)),
                "unexpected connector receipt"
            );
            let confirmed = host.submit(
                &format!("confirm/{id}"),
                Command::Confirm {
                    delivery: id.into(),
                },
            )?;
            // A follow-up withdraws unsent reviews of the earlier ticket state.
            // Keep the outbox ID so an in-flight send can still be reconciled.
            if let Receipt::Ticket(ticket) = confirmed {
                self.journal.execute(
                    "UPDATE messages SET ticket=? WHERE delivery=?",
                    params![ticket, id],
                )?;
                self.journal
                    .execute("UPDATE reports SET abandoned=1 WHERE ticket=?", [ticket])?;
            }
        }
        Ok(())
    }

    fn origin(&self, connection: &str, path: &[String]) -> Result<String> {
        // Engine links outlive stopped tickets. A new mention on the same issue
        // must be able to start fresh, including after switching A -> B -> A.
        if connection == "github" && self.github_epoch != 0 {
            return Ok(serde_json::to_string(&(
                connection,
                path,
                self.github_epoch,
            ))?);
        }
        thread(connection, path)
    }

    pub(crate) fn bind_sources(
        &mut self,
        sources: &[(String, String)],
        managed: bool,
    ) -> Result<()> {
        let tx = self.journal.transaction()?;
        let mut change = None;
        for (connection, identity) in sources {
            tx.execute(
                "INSERT OR IGNORE INTO sources(connection,identity) VALUES(?,?)",
                params![connection, identity],
            )?;
            let saved: String = tx.query_row(
                "SELECT identity FROM sources WHERE connection=?",
                [connection],
                |r| r.get(0),
            )?;
            if &saved != identity {
                ensure!(
                    managed && connection == "github",
                    "{connection} identity changed, use a separate state directory"
                );
                change = Some((saved, identity));
            }
        }
        if let Some((previous, current)) = change {
            // Fence Threadport first. A crash before the journal commit leaves
            // the old source ID, so reopening repeats this step safely. Normal
            // configure() below reconciles the revoked inputs with the engine
            // before any driver, listener or sender can start.
            let mut kept = self.queue.bindings()?;
            kept.retain(|rule| rule.connection != "github");
            self.queue.configure(&kept)?;
            tx.execute(
                "INSERT INTO github_switches(previous,current,switched_at) VALUES(?,?,?)",
                params![previous, current, now()],
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO archived_deliveries(ticket,revision,switch_id)
                SELECT ticket,revision,? FROM deliveries",
                [tx.last_insert_rowid()],
            )?;
            tx.execute_batch(
                "DELETE FROM github_cursors;
                DELETE FROM worker_branches;
                DELETE FROM pull_watches;",
            )?;
            tx.execute(
                "UPDATE sources SET identity=? WHERE connection='github'",
                [current],
            )?;
        }
        self.github_epoch =
            tx.query_row("SELECT COALESCE(MAX(id),0) FROM github_switches", [], |r| {
                r.get(0)
            })?;
        tx.commit()?;
        Ok(())
    }
    fn configure(&mut self, host: &InstanceHost, mut rules: Vec<Binding>) -> Result<()> {
        let snapshot = host.snapshot()?;
        ensure!(
            format!("superagent:{}", snapshot.instance) == self.target,
            "instance mismatch"
        );
        let mut names = std::collections::HashSet::new();
        for rule in &mut rules {
            ensure!(
                !rule.id.trim().is_empty() && names.insert(rule.id.clone()),
                "expected unique nonempty binding IDs"
            );
            ensure!(
                matches!(rule.connection.as_str(), "github" | "feishu" | "device"),
                "unsupported connection"
            );
            ensure!(
                rule.target == self.target
                    || rule
                        .target
                        .strip_prefix("session:")
                        .is_some_and(|s| !s.trim().is_empty()),
                "unrecognized target"
            );
            // A webhook can already be durable in Threadport without having
            // reached Engine::Receive. Include the execution resource in the
            // internal binding identity so a change fences those inputs too.
            let project = if rule.target != self.target {
                None
            } else if rule.connection != "device" && !snapshot.policy.targets.is_empty() {
                let target = binding_target(rule)?;
                snapshot
                    .policy
                    .targets
                    .iter()
                    .find(|g| g.id == target)
                    .map(|g| &g.id)
            } else {
                snapshot.policy.project.as_ref().map(|g| &g.id)
            };
            rule.id = serde_json::to_string(&(&rule.id, project))?;
        }
        self.queue.configure(&rules)?;
        // A process may have died before recording the staged id, or between
        // complete and confirm. Reconcile before allowing any new native turn.
        for id in snapshot.staged {
            self.sync(host, &id)?;
        }
        let tracked = self
            .journal
            .prepare("SELECT delivery,actor FROM agent_inputs WHERE revoked=0")?
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (id, actor) in tracked {
            if !snapshot.policy.actors.contains(&actor) {
                self.journal
                    .execute("UPDATE agent_inputs SET revoked=1 WHERE delivery=?", [&id])?;
            } else if self.queue.delivery_status(&id)?.revoked {
                self.sync(host, &id)?;
            }
        }
        self.queue.recover_sends(now())?;
        Ok(())
    }

    fn allowed(&self, delivery: &str) -> Result<bool> {
        let admitted = self.queue.delivery_status(delivery)?;
        let revoked: bool = self.journal.query_row(
            "SELECT EXISTS(SELECT 1 FROM agent_inputs WHERE delivery=? AND revoked=1)",
            [delivery],
            |r| r.get(0),
        )?;
        Ok(!revoked
            && !admitted.revoked
            && admitted.state == "done"
            && admitted.receipt == Some(receipt(delivery)))
    }

    // Read access survives muting. The queue also enforces the current
    // delivery's reply permission at enqueue and at send time.
    fn reply_allowed(&self, delivery: &str) -> Result<bool> {
        Ok(self.allowed(delivery)? && self.queue.can_reply(delivery)?)
    }

    /// Execute only records an intent. Inspect is read-only even if the driver
    /// died before enqueueing the report or saving Threadport's outbox ID.
    pub(crate) fn observe_reply(&mut self, c: &Claim) -> Result<Outcome> {
        let Effect::SendReply {
            delivery,
            text,
            ticket,
        } = &c.effect
        else {
            anyhow::bail!("expected reply")
        };
        let key = format!("effect/{}", c.lease.effect);
        ensure!(
            format!("superagent:{}", c.lease.instance) == self.target,
            "reply instance mismatch"
        );
        let can_reply: bool = self
            .journal
            .query_row(
                "SELECT can_reply FROM agent_inputs WHERE delivery=?",
                [delivery],
                |r| r.get(0),
            )
            .context("unknown reply origin")?;
        let allowed = can_reply && self.reply_allowed(delivery)?;
        if c.mode == Mode::Execute && allowed {
            self.intent(delivery, &key, text, *ticket)?;
        }
        let entry = self
            .journal
            .query_row(
                "SELECT body,outbox,abandoned FROM reports WHERE delivery=? AND report=?",
                params![delivery, key],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, bool>(2)?,
                    ))
                },
            )
            .optional()?;
        let denied = Outcome::Failed {
            reason: "Reply no longer authorized".into(),
        };
        let Some((body, outbox, abandoned)) = entry else {
            return Ok(if allowed {
                Outcome::Absent { retry_after: 0 }
            } else {
                denied
            });
        };
        ensure!(body == *text, "reply identity conflict");
        let allowed = allowed && !abandoned;
        let pending = Outcome::Unknown { inspect_after: 500 };
        let Some(id) = outbox else {
            return Ok(if allowed { pending } else { denied });
        };
        let status = self.queue.send_status(&id)?;
        Ok(match status.state.as_str() {
            "sent" => Outcome::Sent {
                receipt: status.receipt.context("platform receipt missing")?,
            },
            "failed" => Outcome::Failed {
                reason: "Platform rejected reply".into(),
            },
            "ready" if !allowed => denied,
            "unknown" => Outcome::Unknown {
                inspect_after: 5000,
            },
            _ => pending,
        })
    }
    fn intent(&self, id: &str, report: &str, body: &str, ticket: Option<engine::Id>) -> Result<()> {
        ensure!(!body.trim().is_empty(), "empty response");
        self.journal.execute(
            "INSERT OR IGNORE INTO reports(delivery,report,body,ticket) VALUES(?,?,?,?)",
            params![id, report, body, ticket],
        )?;
        Ok(())
    }
    pub(crate) fn flush(&mut self) -> Result<bool> {
        let item = self
            .journal
            .query_row(
                "SELECT delivery,report,body FROM reports
             WHERE outbox IS NULL AND abandoned=0 ORDER BY rowid LIMIT 1",
                [],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((id, key, body)) = item else {
            return Ok(false);
        };
        if key == "control" {
            let state = self.queue.delivery_status(&id)?;
            if !state.revoked && !matches!(state.state.as_str(), "done" | "failed") {
                return Ok(false);
            }
        }
        let outbox = if self.reply_allowed(&id)? {
            Some(self.queue.report(&id, &key, &body)?)
        } else {
            None
        };
        self.journal.execute(
            "UPDATE reports SET outbox=?,abandoned=? WHERE delivery=? AND report=?",
            params![outbox, outbox.is_none(), id, key],
        )?;
        Ok(true)
    }
    pub(crate) fn claim_ordinary(&mut self) -> Result<Option<(String, String, String)>> {
        loop {
            let item = self
                .journal
                .query_row(
                    "SELECT delivery,target,body FROM ordinary a WHERE state='queued'
                AND NOT EXISTS(SELECT 1 FROM ordinary b
                    WHERE b.target=a.target AND b.state IN ('running','uncertain'))
                ORDER BY rowid LIMIT 1",
                    [],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    },
                )
                .optional()?;
            let Some((id, target, body)) = item else {
                return Ok(None);
            };
            let status = self.queue.delivery_status(&id)?;
            if !status.revoked && status.state != "done" {
                return Ok(None);
            }
            if !self.allowed(&id)? {
                self.journal
                    .execute("UPDATE ordinary SET state='revoked' WHERE delivery=?", [id])?;
                continue;
            }
            self.journal.execute(
                "UPDATE ordinary SET state='running' WHERE delivery=?",
                [&id],
            )?;
            return Ok(Some((id, target, body)));
        }
    }
    pub(crate) fn settle_ordinary(&mut self, id: &str, result: Option<&str>) -> Result<()> {
        let can_reply: bool = self.journal.query_row(
            "SELECT can_reply FROM ordinary WHERE delivery=? AND state='running'",
            [id],
            |r| r.get(0),
        )?;
        let tx = self.journal.transaction()?;
        if let Some(text) = result.filter(|s| can_reply && !s.trim().is_empty()) {
            tx.execute(
                "INSERT INTO reports(delivery,report,body) VALUES(?,'session',?)",
                params![id, text],
            )?;
        }
        tx.execute(
            "UPDATE ordinary SET state=? WHERE delivery=?",
            params![
                if result.is_some() {
                    "done"
                } else {
                    "uncertain"
                },
                id
            ],
        )?;
        tx.commit()?;
        Ok(())
    }
}

impl Bridge {
    pub(crate) fn claim_send(
        &mut self,
        connection: &str,
        host: &InstanceHost,
    ) -> Result<Option<threadport_sqlite::Dispatch>> {
        let Some(d) = self.queue.claim_send(connection, now(), 90)? else {
            return Ok(None);
        };
        let (delivery, report, ticket, abandoned) = self.journal.query_row(
            "SELECT delivery,report,ticket,abandoned FROM reports WHERE outbox=?",
            [&d.reply.id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<engine::Id>>(2)?,
                    r.get::<_, bool>(3)?,
                ))
            },
        )?;
        let mut allowed = !abandoned && self.allowed(&delivery)?;
        if allowed && report != "session" && report != "control" {
            let snapshot = host.snapshot()?;
            if let Some(ticket) = ticket {
                allowed = snapshot.tickets.iter().any(|t| {
                    t.assignment.ticket == ticket
                        && !matches!(t.phase, engine::Phase::Stopping | engine::Phase::Stopped)
                });
            }
            if allowed && snapshot.policy.paused {
                // Keep other targets on the same connection responsive.
                self.queue
                    .settle(&d, threadport::Outcome::Retryable, now(), 10)?;
                return Ok(None);
            }
        }
        if !allowed {
            self.queue
                .settle(&d, threadport::Outcome::Rejected, now(), 0)?;
            return Ok(None);
        }
        Ok(Some(d))
    }
    pub(crate) fn skip_ordinary(&self, id: &str) -> Result<()> {
        ensure!(
            self.journal.execute(
                "UPDATE ordinary SET state='skipped' WHERE delivery=? AND state='uncertain'",
                [id]
            )? == 1,
            "not an uncertain delivery"
        );
        Ok(())
    }
    pub(crate) fn overview(&mut self) -> Result<serde_json::Value> {
        use serde_json::json;
        let messages = self
            .journal
            .prepare(
                "SELECT seq,delivery,role,body,origin,ticket FROM messages
             ORDER BY seq DESC LIMIT 50",
            )?
            .query_map([], |r| {
                Ok(json!({
                    "seq":r.get::<_,i64>(0)?,
                    "id":r.get::<_,String>(1)?,
                    "role":r.get::<_,String>(2)?,
                    "text":r.get::<_,String>(3)?,
                    "origin":r.get::<_,Option<String>>(4)?,
                    "ticket":r.get::<_,Option<i64>>(5)?
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let deliveries = self
            .journal
            .prepare(
                "SELECT ticket,revision,sha,branch,url,a.switch_id IS NOT NULL
                FROM deliveries d LEFT JOIN archived_deliveries a USING(ticket,revision)
                ORDER BY d.rowid DESC",
            )?
            .query_map([], |r| {
                Ok(json!({
                    "ticket":r.get::<_,i64>(0)?,
                    "revision":r.get::<_,i64>(1)?,
                    "sha":r.get::<_,String>(2)?,
                    "branch":r.get::<_,String>(3)?,
                    "url":r.get::<_,Option<String>>(4)?, "archived":r.get::<_,bool>(5)?
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(json!({"messages":messages,"channels":self.diagnostics()?,"deliveries":deliveries}))
    }

    pub(crate) fn diagnostics(&mut self) -> Result<serde_json::Value> {
        self.queue.recover_sends(now())?;
        let uncertain = self
            .journal
            .prepare("SELECT delivery FROM ordinary WHERE state='uncertain'")?
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut reports = Vec::new();
        let mut stmt = self.journal.prepare(
            "SELECT delivery,report,outbox,abandoned FROM reports ORDER BY rowid DESC LIMIT 20",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let id: Option<String> = row.get(2)?;
            let (state, receipt) = if let Some(id) = &id {
                let status = self.queue.send_status(id)?;
                (
                    if (status.revoked || row.get::<_, bool>(3)?) && status.state == "ready" {
                        "revoked".into()
                    } else {
                        status.state
                    },
                    status.receipt,
                )
            } else if row.get::<_, bool>(3)? {
                ("revoked".into(), None)
            } else {
                ("pending".into(), None)
            };
            reports.push(serde_json::json!({
                "delivery": row.get::<_,String>(0)?,
                "report": row.get::<_,String>(1)?,
                "outbox": id,
                "state": state,
                "receipt": receipt,
            }));
        }
        Ok(serde_json::json!({
            "recent_reports": reports,
            "unknown_sends": self.queue.unknown_sends()?,
            "uncertain_sessions": uncertain,
        }))
    }
}

#[async_trait]
pub(crate) trait SourceReader: Send + Sync {
    fn connection(&self) -> &str;
    async fn read(&self, event: &Event, page: Option<u32>) -> Result<threadport::ThreadPage>;
}

impl Bridge {
    fn active_event(&self, id: &str) -> Result<Option<Event>> {
        let admitted: bool = self.journal.query_row(
            "SELECT EXISTS(SELECT 1 FROM agent_inputs WHERE delivery=? AND revoked=0)",
            [id],
            |r| r.get(0),
        )?;
        if !admitted {
            return Ok(None);
        }
        Ok(self.queue.delivered_event(&self.target, id)?)
    }
}

impl Queue {
    /// First successful contextual read is stable across dispatch, follow-ups
    /// and restarts. Explicit page reads leave the original evidence intact.
    pub(crate) async fn source_page(
        &self,
        delivery: &str,
        readers: &[Arc<dyn SourceReader>],
        page: Option<u32>,
        refresh: bool,
    ) -> Result<Option<serde_json::Value>> {
        let id = delivery.to_owned();
        let (event, cached) = self
            .run(move |b| {
                let event = b.active_event(&id)?;
                let snapshot: Option<String> = if refresh || page.is_some() || event.is_none() {
                    None
                } else {
                    b.journal
                        .query_row(
                            "SELECT body FROM source_snapshots WHERE delivery=?",
                            [&id],
                            |r| r.get(0),
                        )
                        .optional()?
                };
                Ok((event, snapshot))
            })
            .await?;
        let Some(event) = event else { return Ok(None) };
        let Some(reader) = readers
            .iter()
            .find(|reader| reader.connection() == event.connection)
        else {
            return Ok(None);
        };
        if let Some(body) = cached {
            return Ok(Some(serde_json::from_str(&body)?));
        }
        // Do not hold the handoff/engine locks across provider IO.
        let data = reader.read(&event, page).await?;
        let id = delivery.to_owned();
        self.run(move |b| {
            ensure!(
                b.active_event(&id)?.as_ref() == Some(&event),
                "source binding revoked"
            );
            if page.is_none() {
                b.journal.execute(
                    "INSERT OR IGNORE INTO source_snapshots(delivery,body) VALUES(?,?)",
                    params![id, serde_json::to_string(&data)?],
                )?;
            }
            Ok(Some(serde_json::to_value(data)?))
        })
        .await
    }
}
