//! Pairing is scoped to one manager slot and never enters the message journal.
use super::*;
use std::sync::Mutex;
use tokio::{task::JoinHandle, time::Instant};
use uuid::Uuid;

const LIFETIME: Duration = Duration::from_secs(300);

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Peer {
    pub chat: String,
    pub actor: String,
}

#[derive(Clone)]
pub(crate) struct Proof {
    app_id: String,
    bot: String,
    rule: String,
    tenant: String,
    peer: Peer,
}
impl Proof {
    pub(super) fn verify(&self, app_id: &str, bot: &Bot, rule: &str, peer: &Peer) -> Result<&str> {
        ensure!(
            self.app_id == app_id
                && self.bot == bot.open_id
                && self.rule == rule
                && self.peer == *peer,
            "Feishu pairing does not match this binding"
        );
        Ok(&self.tenant)
    }
}

struct Challenge {
    id: Uuid,
    app_id: String,
    bot: Bot,
    rule: String,
    code: String,
    expires: Instant,
    proof: Option<Proof>,
    error: Option<String>,
}

#[derive(Clone, Default)]
pub(crate) struct Inbox(Arc<Mutex<Option<Challenge>>>);

impl Inbox {
    // Swallow pairing commands even after timeout, confirmation, or provider retry.
    pub(super) fn capture(&self, message: &SocketMessage) -> bool {
        let event = &message.event;
        let text = event.text.trim();
        let mut words = text
            .split_whitespace()
            .skip_while(|w| w.starts_with("@_user_"));
        if !words
            .next()
            .is_some_and(|word| word.eq_ignore_ascii_case("/pair"))
        {
            return false;
        }
        if !message.direct
            || event.from_self
            || !event.actor.starts_with("ou_")
            || !event
                .path
                .first()
                .is_some_and(|chat| chat.starts_with("oc_"))
            || message.tenant_key.is_empty()
        {
            return true;
        }
        let mut slot = self.0.lock().unwrap();
        if let Some(c) = slot.as_mut() {
            if c.proof.is_none() && Instant::now() < c.expires && text.eq_ignore_ascii_case(&c.code)
            {
                c.proof = Some(Proof {
                    app_id: c.app_id.clone(),
                    bot: c.bot.open_id.clone(),
                    rule: c.rule.clone(),
                    tenant: message.tenant_key.clone(),
                    peer: Peer {
                        chat: event.path[0].clone(),
                        actor: event.actor.clone(),
                    },
                });
            }
        }
        true
    }
}

// Pre-configuration uses a short-lived socket. A running instance always
// supplies its existing inbox so the provider never splits traffic.
#[derive(Default)]
pub(crate) struct Pairing {
    pub(crate) inbox: Inbox,
    listener: Option<JoinHandle<()>>,
}

impl Drop for Pairing {
    fn drop(&mut self) {
        if let Some(task) = self.listener.take() {
            task.abort();
        }
    }
}

impl Pairing {
    pub(crate) fn reserved(&self, app: &str) -> bool {
        self.inbox
            .0
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|c| c.app_id == app && c.expires > Instant::now())
    }

    pub(crate) async fn cancel(&mut self, id: &str) {
        let current = self
            .inbox
            .0
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|c| c.id.to_string() == id);
        if current {
            self.clear().await;
        }
    }

    pub(crate) async fn clear(&mut self) {
        self.inbox.0.lock().unwrap().take();
        if let Some(task) = self.listener.take() {
            task.abort();
            let _ = task.await;
        }
    }

    fn issue(&self, app_id: &str, bot: Bot, rule: String) -> Value {
        let code = format!("/pair {}", &Uuid::new_v4().simple().to_string()[..12]);
        let id = Uuid::new_v4();
        let result = json!({"id":id.to_string(), "code":code, "bot":bot});
        *self.inbox.0.lock().unwrap() = Some(Challenge {
            id,
            app_id: app_id.to_owned(),
            bot,
            rule,
            code,
            expires: Instant::now() + LIFETIME,
            proof: None,
            error: None,
        });
        result
    }

    pub(crate) async fn start(
        &mut self,
        prior: &Options,
        instance: &str,
        app_id: &str,
        secret: &str,
        rule: String,
        connected: bool,
    ) -> Result<Value> {
        ensure!(!rule.trim().is_empty(), "Feishu binding required");
        let app_id = app_id.trim();
        let (app, dir) = prior.verify_app(instance, app_id, secret).await?;
        let bot = dir.bot;
        self.clear().await;
        let result = self.issue(app_id, bot.clone(), rule);
        if !connected {
            let inbox = self.inbox.clone();
            let tenant = prior.verified.as_ref().map(|v| v.tenant.clone());
            let (tx, mut rx) = watch::channel(false);
            self.listener = Some(tokio::spawn(async move {
                let listener = app.listen_messages(
                    tenant.as_deref(),
                    &bot.open_id,
                    |msg| {
                        inbox.capture(&msg);
                        std::future::ready(true)
                    },
                    |state| {
                        let mut slot = inbox.0.lock().unwrap();
                        if let Some(c) = slot.as_mut() {
                            match state {
                                State::Connected => {
                                    c.error = None;
                                    tx.send_replace(true);
                                }
                                State::Retrying { error, .. } => {
                                    c.error = Some(error.to_string());
                                    tx.send_replace(true);
                                }
                                _ => {}
                            }
                        }
                    },
                );
                let _ = tokio::time::timeout(LIFETIME, listener).await;
            }));
            if !matches!(
                tokio::time::timeout(Duration::from_secs(15), rx.changed()).await,
                Ok(Ok(()))
            ) {
                self.clear().await;
                anyhow::bail!("Timed out connecting to Feishu");
            }
            let error = self
                .inbox
                .0
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|c| c.error.clone());
            if let Some(err) = error {
                self.clear().await;
                anyhow::bail!(err);
            }
        }
        Ok(result)
    }

    pub(crate) fn proof(&self, id: &str) -> Result<Option<Proof>> {
        let slot = self.inbox.0.lock().unwrap();
        let c = slot
            .as_ref()
            .filter(|c| c.id.to_string() == id && Instant::now() < c.expires)
            .context("Feishu pairing expired. Generate a new code.")?;
        if let Some(error) = &c.error {
            anyhow::bail!("{error}");
        }
        Ok(c.proof.clone())
    }

    pub(crate) fn status(&self, id: &str) -> Result<Value> {
        Ok(match self.proof(id)? {
            None => json!({"pending": true}),
            Some(p) => json!({"peer": p.peer, "tenant":p.tenant}),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn helper() -> Bot {
        Bot {
            name: "Helper".into(),
            open_id: "ou_bot".into(),
        }
    }
    fn message(text: &str) -> SocketMessage {
        SocketMessage {
            direct: true,
            tenant_key: "tenant".into(),
            event: threadport::Event {
                connection: "feishu".into(),
                id: "om_id".into(),
                path: vec!["oc_dm".into(), "om_id".into()],
                actor: "ou_alice".into(),
                text: text.into(),
                addressed: true,
                from_self: false,
                reply_to: Some("om_id".into()),
            },
        }
    }

    #[tokio::test]
    async fn only_first_direct_sender_can_pair_before_expiration() -> Result<()> {
        let mut pairing = Pairing::default();
        let start = pairing.issue("cli_app", helper(), "dm".into());
        let id = start["id"].as_str().unwrap();
        let mut msg = message(start["code"].as_str().unwrap());
        assert!(pairing.reserved("cli_app"));
        assert!(pairing.inbox.capture(&message("/pair incorrect")));
        assert!(!pairing.inbox.capture(&message("explain /pair usage")));
        msg.direct = false;
        assert!(pairing.inbox.capture(&msg));
        msg.direct = true;
        msg.event.from_self = true;
        assert!(pairing.inbox.capture(&msg));
        assert_eq!(pairing.status(id)?, json!({"pending":true}));
        msg.event.from_self = false;
        assert!(pairing.inbox.capture(&msg));
        msg.event.actor = "ou_bob".into();
        assert!(pairing.inbox.capture(&msg));
        assert_eq!(pairing.status(id)?["peer"]["actor"], "ou_alice");
        assert!(pairing.status(start["code"].as_str().unwrap()).is_err());
        pairing.inbox.0.lock().unwrap().as_mut().unwrap().expires = Instant::now();
        assert!(pairing.proof(id).is_err());
        assert!(!pairing.reserved("cli_app"));
        let next = pairing.issue("cli_app", helper(), "dm".into());
        let next_id = next["id"].as_str().unwrap();
        pairing.cancel(id).await;
        assert!(pairing.inbox.capture(&msg));
        assert!(pairing.proof(next_id)?.is_none());
        pairing.cancel(next_id).await;
        assert!(pairing.proof(next_id).is_err());
        assert!(pairing.inbox.capture(&msg));
        Ok(())
    }

    #[tokio::test]
    async fn verified_binding_pins_app_tenant_peer_and_chat() -> Result<()> {
        let pairing = Pairing::default();
        let bot = helper();
        let start = pairing.issue("cli_app", bot.clone(), "dm".into());
        pairing
            .inbox
            .capture(&message(start["code"].as_str().unwrap()));
        let proof = pairing.proof(start["id"].as_str().unwrap())?.unwrap();
        let peer = proof.peer.clone();
        let mut rule = Binding {
            id: "dm".into(),
            connection: "feishu".into(),
            target: "superagent:default".into(),
            path: vec![peer.chat.clone()],
            actors: vec![peer.actor.clone()],
            enabled: true,
            reply: true,
            require_addressed: false,
        };
        let mut options = Options {
            app_id: "cli_app".into(),
            direct: BTreeMap::from([(rule.id.clone(), peer.clone())]),
            ..Default::default()
        };
        let prior = Options::default();
        assert!(options.verify_direct(&rule, &bot, &prior, None).is_err());
        assert!(proof.verify("other", &bot, "dm", &peer).is_err());
        assert!(proof.verify("cli_app", &bot, "other", &peer).is_err());
        assert!(proof
            .verify(
                "cli_app",
                &Bot {
                    open_id: "ou_other".into(),
                    ..helper()
                },
                "dm",
                &peer
            )
            .is_err());
        rule.actors.push("ou_other".into());
        assert!(options
            .verify_direct(&rule, &bot, &prior, Some(&proof))
            .is_err());
        rule.actors.pop();
        options.verify_direct(&rule, &bot, &prior, Some(&proof))?;
        let saved: Options = serde_json::from_value(serde_json::to_value(&options)?)?;
        options.verify_direct(&rule, &bot, &saved, None)?;
        assert!(options.pin(&bot, "different", &saved).is_err());
        let mut msg = message("hi");
        let peers = [peer];
        assert!(!accepts_chat(&[], &msg));
        assert!(accepts_chat(&peers, &msg));
        assert_eq!(threadport::route(&msg.event, &[rule.clone()])?.id, "dm");
        msg.event.actor = "ou_other".into();
        assert!(!accepts_chat(&peers, &msg));
        msg.direct = false;
        assert!(!accepts_chat(&peers, &msg));
        msg.event.path[0] = "oc_group".into();
        assert!(accepts_chat(&peers, &msg));
        rule.enabled = false;
        options
            .resolve("default", &[rule.clone()], &saved, "", None)
            .await?;
        assert_eq!(options.direct, saved.direct);
        rule.actors = vec!["ou_other".into()];
        options.direct.get_mut("dm").unwrap().actor = "ou_other".into();
        assert!(options
            .resolve("default", &[rule], &saved, "", None)
            .await
            .is_err());
        options.resolve("default", &[], &saved, "", None).await?;
        assert!(options.direct.is_empty());
        Ok(())
    }
}
