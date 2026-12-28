//! Device-owned Feishu profiles. Signed URLs and credentials stay on the execution device.
use super::*;
mod pairing;
use openbitfun_services_core::credential_vault::CredentialVault;
use pairing::Peer;
pub(super) use pairing::{Inbox, Pairing};
use serde::Serialize;
use serde_json::{json, Value};
use threadport_webhooks::feishu::app::{App, Bot, Directory, Entry, SocketMessage, State};
use tokio::sync::watch;

#[derive(Default, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Mode {
    #[default]
    Socket,
    Webhook,
}

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Options {
    mode: Mode,
    app_id: String,
    verified: Option<Identity>,
    labels: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    direct: BTreeMap<String, Peer>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Identity {
    bot: Bot,
    tenant: String,
}

fn vault() -> Result<CredentialVault> {
    let root = owner::root()?;
    Ok(CredentialVault::new(
        root.join("feishu.key"),
        root.join("feishu.vault"),
    ))
}

impl Options {
    pub(super) fn webhook() -> Self {
        Self {
            mode: Mode::Webhook,
            ..Default::default()
        }
    }
    pub(super) fn socket(&self) -> bool {
        self.mode == Mode::Socket
    }
    pub(super) fn listener_id(&self, rules: &[Binding]) -> Option<&str> {
        (self.socket() && rules.iter().any(|b| b.connection == "feishu" && b.enabled))
            .then_some(self.app_id.as_str())
    }
    fn key(&self, instance: &str) -> String {
        format!("{instance}/{}", self.app_id)
    }

    async fn app(&self, instance: &str, secret: &str) -> Result<App> {
        ensure!(!self.app_id.is_empty(), "Feishu App ID required");
        let secret = if secret.trim().is_empty() {
            ensure!(self.verified.is_some(), "Feishu App Secret required");
            String::from_utf8(
                vault()?
                    .get(&self.key(instance))
                    .await?
                    .context("Feishu App Secret required")?,
            )?
        } else {
            secret.trim().to_owned()
        };
        Ok(App::new("feishu".into(), self.app_id.clone(), secret)?)
    }

    async fn verify_app(
        &self,
        instance: &str,
        app_id: &str,
        secret: &str,
    ) -> Result<(App, Directory)> {
        let app_id = app_id.trim();
        ensure!(
            self.verified.is_none() || app_id == self.app_id,
            "Different Feishu app, create a separate instance"
        );
        let input = Self {
            app_id: app_id.into(),
            ..self.clone()
        };
        let app = input.app(instance, secret).await?;
        let dir = app.directory().await?;
        ensure!(
            self.verified
                .as_ref()
                .is_none_or(|v| v.bot.open_id == dir.bot.open_id),
            "Feishu bot identity changed"
        );
        Ok((app, dir))
    }

    pub(super) async fn lookup(
        &self,
        instance: &str,
        app_id: &str,
        secret: &str,
        chat: Option<&str>,
        query: &str,
    ) -> Result<Value> {
        let (_, dir) = self.verify_app(instance, app_id, secret).await?;
        let groups = dir.groups().await?;
        let entries = if let Some(chat) = chat {
            let group = groups
                .iter()
                .find(|g| g.id == chat)
                .context("Add this bot to the selected Feishu group first")?;
            dir.members(chat)
                .await?
                .into_iter()
                .filter(|m| m.tenant_key == group.tenant_key)
                .collect()
        } else {
            groups
        };
        Ok(results(&dir.bot, entries, query))
    }

    // Re-read all selected identities. A client-provided display name or
    // verification result never grants access.
    pub(super) async fn resolve(
        &mut self,
        instance: &str,
        rules: &[Binding],
        prior: &Self,
        secret: &str,
        proof: Option<&pairing::Proof>,
    ) -> Result<()> {
        let bindings: Vec<_> = rules.iter().filter(|r| r.connection == "feishu").collect();
        if bindings.is_empty() {
            *self = Self::default();
            return Ok(());
        }
        if !self.socket() {
            ensure!(
                self.direct.is_empty(),
                "Direct messages require a Feishu long connection"
            );
            *self = Self::webhook();
            return Ok(());
        }
        self.app_id = self.app_id.trim().to_owned();
        self.verified = None;
        self.labels.clear();
        self.direct
            .retain(|id, _| bindings.iter().any(|b| &b.id == id));
        let any_enabled = bindings.iter().any(|b| b.enabled);
        if !any_enabled
            && proof.is_none()
            && secret.trim().is_empty()
            && prior.socket()
            && prior.app_id == self.app_id
        {
            self.verified = prior.verified.clone();
            self.labels = prior.labels.clone();
            for rule in bindings {
                if let Some(peer) = self.direct.get(&rule.id) {
                    ensure!(
                        prior.direct.get(&rule.id) == Some(peer) && peer.matches(rule),
                        "Pair this Feishu user before saving"
                    );
                }
            }
            return Ok(());
        }
        let (_, dir) = prior.verify_app(instance, &self.app_id, secret).await?;
        let groups = if bindings
            .iter()
            .any(|b| !self.direct.contains_key(&b.id) && (b.enabled || !any_enabled))
        {
            dir.groups().await?
        } else {
            vec![]
        };
        let mut members = BTreeMap::new();
        for b in &bindings {
            if self.direct.contains_key(&b.id) {
                self.verify_direct(b, &dir.bot, prior, proof)?;
                continue;
            }
            if !b.enabled && any_enabled {
                continue;
            }
            let id = b.path.first().context("Select a Feishu group")?;
            let group = groups
                .iter()
                .find(|g| g.id == *id)
                .context("Select a group containing the Feishu bot")?;
            self.pin(&dir.bot, &group.tenant_key, prior)?;
            if !members.contains_key(id) {
                members.insert(id.clone(), dir.members(id).await?);
            }
            self.bind(&dir.bot, group, &members[id], b)?;
        }
        Ok(())
    }

    fn verify_direct(
        &mut self,
        rule: &Binding,
        bot: &Bot,
        prior: &Self,
        proof: Option<&pairing::Proof>,
    ) -> Result<()> {
        let peer = self
            .direct
            .get(&rule.id)
            .context("Missing Feishu direct conversation")?;
        ensure!(
            peer.matches(rule),
            "Confirm the Feishu direct conversation before saving"
        );
        let tenant = if prior.app_id == self.app_id && prior.direct.get(&rule.id) == Some(peer) {
            &prior
                .verified
                .as_ref()
                .context("Missing Feishu identity")?
                .tenant
        } else {
            proof
                .context("Pair this Feishu user before saving")?
                .verify(&self.app_id, bot, &rule.id, peer)?
        };
        self.pin(bot, tenant, prior)
    }

    fn pin(&mut self, bot: &Bot, tenant: &str, prior: &Self) -> Result<()> {
        ensure!(
            !tenant.is_empty()
                && [self.verified.as_ref(), prior.verified.as_ref()]
                    .into_iter()
                    .flatten()
                    .all(|v| v.tenant == tenant && v.bot.open_id == bot.open_id),
            "Feishu tenant or bot changed"
        );
        self.verified = Some(Identity {
            bot: bot.clone(),
            tenant: tenant.into(),
        });
        Ok(())
    }

    fn bind(&mut self, bot: &Bot, group: &Entry, members: &[Entry], rule: &Binding) -> Result<()> {
        ensure!(!rule.actors.is_empty(), "Select at least one Feishu member");
        for actor in &rule.actors {
            let m = members
                .iter()
                .find(|m| m.id == *actor && m.tenant_key == group.tenant_key && m.id != bot.open_id)
                .context("Select members of the selected Feishu group")?;
            self.labels.insert(actor.clone(), m.name.clone());
        }
        self.labels.insert(group.id.clone(), group.name.clone());
        Ok(())
    }

    pub(super) async fn save_secret(&self, instance: &str, secret: &str) -> Result<()> {
        if self.verified.is_some() && !secret.trim().is_empty() {
            vault()?
                .set(&self.key(instance), secret.trim().as_bytes())
                .await?;
        }
        Ok(())
    }
    pub(super) async fn forget_removed(&self, instance: &str, next: &Self) -> Result<()> {
        if self.verified.is_some() && next.verified.is_none() {
            vault()?.remove(&self.key(instance)).await?;
        }
        Ok(())
    }
    pub(super) async fn attach(
        &self,
        cfg: &Config,
        hooks: &mut Hooks,
        inbox: Inbox,
    ) -> Result<Option<Connection>> {
        if self.listener_id(&cfg.bindings).is_none() {
            return Ok(None);
        }
        let identity = self
            .verified
            .clone()
            .context("Verify Feishu app and select a conversation")?;
        let app = self.app(&cfg.instance, "").await?;
        hooks.identities.push((
            "feishu".into(),
            json!([self.app_id, identity.tenant, identity.bot.open_id]).to_string(),
        ));
        hooks.readers.push(app.sender());
        if cfg
            .bindings
            .iter()
            .any(|b| b.connection == "feishu" && b.enabled && b.reply)
        {
            hooks.senders.push(("feishu", app.sender()));
        }
        let (health, _) = watch::channel(json!({"state":"starting"}));
        Ok(Some(Connection {
            app,
            identity,
            inbox,
            peers: cfg
                .bindings
                .iter()
                .filter(|b| b.enabled && b.connection == "feishu")
                .filter_map(|b| self.direct.get(&b.id).filter(|p| p.matches(b)).cloned())
                .collect(),
            health,
        }))
    }
}

fn results(bot: &Bot, entries: Vec<Entry>, query: &str) -> Value {
    let term = query.trim().to_lowercase();
    let mut hits: Vec<_> = entries
        .into_iter()
        .filter(|e| {
            e.id != bot.open_id
                && (e.name.to_lowercase().contains(&term) || e.id.to_lowercase().contains(&term))
        })
        .collect();
    hits.sort_by(|a, b| (&a.name, &a.id).cmp(&(&b.name, &b.id)));
    let total = hits.len();
    hits.truncate(20);
    json!({"bot":bot,"items":hits,"more":total>hits.len()})
}

impl Peer {
    fn matches(&self, rule: &Binding) -> bool {
        rule.path == [self.chat.as_str()]
            && rule.actors == [self.actor.as_str()]
            && !rule.require_addressed
            && !self.actor.is_empty()
            && !self.chat.is_empty()
    }
}

fn accepts_chat(peers: &[Peer], message: &SocketMessage) -> bool {
    let Some(chat) = message.event.path.first() else {
        return false;
    };
    match peers.iter().find(|peer| &peer.chat == chat) {
        Some(peer) => message.direct && message.event.actor == peer.actor,
        None => !message.direct,
    }
}

pub(super) struct Connection {
    app: App,
    identity: Identity,
    health: watch::Sender<Value>,
    inbox: Inbox,
    peers: Vec<Peer>,
}
impl Connection {
    pub(super) fn health(&self) -> watch::Receiver<Value> {
        self.health.subscribe()
    }
    async fn deliver(&self, queue: &Queue, message: SocketMessage) -> bool {
        self.inbox.capture(&message)
            || !accepts_chat(&self.peers, &message)
            || queue.ingest_channel(message.event).await.is_ok()
    }

    pub(super) async fn run(self, queue: Queue, stop: CancellationToken) -> Result<()> {
        let listener = self.app.listen_messages(
            Some(&self.identity.tenant),
            &self.identity.bot.open_id,
            |message| self.deliver(&queue, message),
            |state| {
                self.health.send_replace(match state {
                    State::Connecting => json!({"state": "starting"}),
                    State::Connected => json!({"state": "ready"}),
                    State::Retrying { error, delay } => json!({
                        "state": "error",
                        "error": error.to_string(),
                        "retry_seconds": delay.as_secs(),
                    }),
                });
            },
        );
        tokio::select! {
            _ = stop.cancelled() => Ok(()),
            _ = listener => Err(anyhow!("Feishu listener ended")),
        }
    }
}

#[cfg(test)]
pub(super) async fn exercise() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut cfg = crate::tests::config(&dir)?;
    cfg.bindings.retain(|b| b.connection == "feishu");
    let b = &mut cfg.bindings[0];
    b.path = vec!["oc_team".into()];
    b.actors = vec!["ou_alice".into()];
    b.reply = false;
    let mut options = Options {
        app_id: "cli_test".into(),
        ..Default::default()
    };
    let bot = Bot {
        open_id: "ou_bot".into(),
        name: "Helper".into(),
    };
    let entry = |id: &str, name: &str| Entry {
        id: id.into(),
        name: name.into(),
        tenant_key: "tenant".into(),
    };
    let group = entry("oc_team", "Team");
    let alice = entry("ou_alice", "Alice");
    let matches = results(
        &bot,
        vec![entry("ou_bot", "Alice Bot"), alice.clone()],
        " ali ",
    );
    assert_eq!(matches["items"], json!([alice]));
    let mut external = alice.clone();
    external.tenant_key = "other".into();
    assert!(options.bind(&bot, &group, &[external], b).is_err());
    assert!(options.bind(&bot, &group, &[], b).is_err());
    options.pin(&bot, &group.tenant_key, &Options::default())?;
    options.bind(&bot, &group, &[alice], b)?;
    assert_eq!(options.labels["ou_alice"], "Alice");
    tokio::fs::create_dir_all(owner::root()?).await?;
    options
        .save_secret(&cfg.instance, "test-only-secret")
        .await?;
    let json = serde_json::to_string(&options)?;
    assert!(!json.contains("test-only-secret"));
    let saved: Options = serde_json::from_str(&json)?;
    assert!(saved.app("another-instance", "").await.is_err());
    let mut untrusted = saved.clone();
    assert!(untrusted
        .resolve(&cfg.instance, &cfg.bindings, &Options::default(), "", None)
        .await
        .is_err());
    let mut hooks = Hooks::configured(&[])?;
    let connection = saved
        .attach(&cfg, &mut hooks, Inbox::default())
        .await?
        .unwrap();
    assert_eq!(connection.health().borrow()["state"], "starting");
    assert!(hooks.feishu.is_none() && hooks.senders.is_empty());
    assert_eq!(hooks.readers.len(), 1);
    assert_eq!(
        hooks.identities[0].1,
        json!(["cli_test", "tenant", "ou_bot"]).to_string()
    );
    cfg.bindings[0].reply = true;
    let mut hooks = Hooks::configured(&[])?;
    saved.attach(&cfg, &mut hooks, Inbox::default()).await?;
    assert_eq!(hooks.senders[0].0, "feishu");

    // Deliver through the real inbox, queue and host with a group and a private
    // chat for the same actor. No app credentials leave the local fixture.
    let mut dm = cfg.bindings[0].clone();
    dm.id = "private".into();
    dm.require_addressed = false;
    dm.path = vec!["oc_direct".into()];
    let mut mixed = saved.clone();
    mixed.direct.insert(
        dm.id.clone(),
        Peer {
            chat: dm.path[0].clone(),
            actor: dm.actors[0].clone(),
        },
    );
    cfg.bindings.push(dm);
    cfg.policy.actors.push("feishu:ou_alice".into());
    let mut hooks = Hooks::configured(&[])?;
    let conn = mixed
        .attach(&cfg, &mut hooks, Inbox::default())
        .await?
        .unwrap();
    let service = Service::open(
        &cfg,
        Arc::new(crate::tests::Script::default()),
        None,
        hooks.identities,
    )
    .await?;
    let q = &service.io.queue;
    let msg = |id: &str, text: &str| SocketMessage {
        tenant_key: "tenant".into(),
        direct: true,
        event: threadport::Event {
            connection: "feishu".into(),
            id: id.into(),
            actor: "ou_alice".into(),
            path: vec!["oc_direct".into(), id.into()],
            text: text.into(),
            addressed: true,
            from_self: false,
            reply_to: Some(id.into()),
        },
    };
    assert!(conn.deliver(q, msg("om_code", "/pair 1234")).await);
    let mut outsider = msg("om_other", "hi");
    outsider.event.actor = "ou_other".into();
    assert!(conn.deliver(q, outsider).await);
    assert!(!q.accept_one(&service.host).await?);
    assert!(conn.deliver(q, msg("om_hello", "hi")).await);
    assert!(q.accept_one(&service.host).await?);
    assert_eq!(service.host.snapshot()?.pending_effects.len(), 1);
    assert!(conn.deliver(q, msg("om_hello", "hi")).await);
    assert!(!q.accept_one(&service.host).await?);
    saved
        .forget_removed(&cfg.instance, &Options::default())
        .await?;
    assert!(saved.app(&cfg.instance, "").await.is_err());
    Ok(())
}
