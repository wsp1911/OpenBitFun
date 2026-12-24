//! Preserve the raw request body through verification. No generic JSON ingress.
use super::*;
use axum::{
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use serde_json::json;
use std::env;
use threadport::{Binding, Inbound, Outcome, Reply, Sender, Source};
use threadport_webhooks::{feishu, github, Error};

#[async_trait]
pub(crate) trait Transport: Send + Sync {
    async fn post(&self, reply: &Reply) -> Outcome;
}
#[async_trait]
impl<T: Sender + Send + Sync> Transport for T {
    async fn post(&self, reply: &Reply) -> Outcome {
        self.send(reply).await
    }
}

#[async_trait]
impl store::SourceReader for feishu::FeishuSender {
    fn connection(&self) -> &str {
        "feishu"
    }
    async fn read(
        &self,
        event: &threadport::Event,
        page: Option<u32>,
    ) -> Result<threadport::ThreadPage> {
        use threadport::ThreadReader;
        Ok(self.read_thread(event, page).await?)
    }
}

pub(crate) struct Hooks {
    pub readers: Vec<Arc<dyn store::SourceReader>>,
    pub identities: Vec<(String, String)>,
    pub github: Option<Arc<github::Github>>,
    pub feishu: Option<Arc<feishu::Feishu>>,
    pub senders: Vec<(&'static str, Arc<dyn Transport>)>,
}

fn credential(key: &str) -> Result<String> {
    env::var(key).with_context(|| format!("missing host environment variable {key}"))
}

impl Hooks {
    pub(crate) fn configured(rules: &[Binding]) -> Result<Self> {
        let mut hooks = Self {
            readers: Vec::new(),
            identities: Vec::new(),
            github: None,
            feishu: None,
            senders: Vec::new(),
        };
        let enabled = |id: &str| rules.iter().any(|r| r.connection == id && r.enabled);
        let outbound = |id: &str| {
            rules
                .iter()
                .any(|r| r.connection == id && r.enabled && r.reply)
        };
        if enabled("github") {
            let bot_id = credential("GITHUB_BOT_ID")?.parse()?;
            hooks
                .identities
                .push(("github".into(), format!("{bot_id}")));
            let source = github::Github::new(
                "github".into(),
                credential("GITHUB_WEBHOOK_SECRET")?,
                credential("GITHUB_BOT_LOGIN")?,
                bot_id,
            )?;
            if outbound("github") {
                hooks.senders.push((
                    "github",
                    Arc::new(source.sender(credential("GITHUB_REPLY_TOKEN")?)?),
                ));
            }
            hooks.github = Some(Arc::new(source));
        }
        if enabled("feishu") {
            let app = credential("FEISHU_APP_ID")?;
            let tenant = credential("FEISHU_TENANT_KEY")?;
            let bot = credential("FEISHU_BOT_OPEN_ID")?;
            hooks
                .identities
                .push(("feishu".into(), json!([app, tenant, bot]).to_string()));
            let source = feishu::Feishu::new(
                "feishu".into(),
                app,
                tenant,
                bot,
                credential("FEISHU_ENCRYPT_KEY")?,
                credential("FEISHU_VERIFICATION_TOKEN")?,
            )?;
            if outbound("feishu")
                || env::var("FEISHU_APP_SECRET").is_ok_and(|s| !s.trim().is_empty())
            {
                let client = Arc::new(source.sender(credential("FEISHU_APP_SECRET")?)?);
                hooks.readers.push(client.clone());
                if outbound("feishu") {
                    hooks.senders.push(("feishu", client));
                }
            }
            hooks.feishu = Some(Arc::new(source));
        }
        Ok(hooks)
    }

    pub(crate) fn router(&self, queue: Queue) -> Router {
        let mut router = Router::new();
        if let Some(gh) = &self.github {
            router = router.merge(
                Router::new()
                    .route("/hooks/github", post(github_hook))
                    .with_state((queue.clone(), gh.clone())),
            );
        }
        if let Some(fs) = &self.feishu {
            router = router.merge(
                Router::new()
                    .route("/hooks/feishu", post(feishu_hook))
                    .with_state((queue, fs.clone())),
            );
        }
        router
    }
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .and_then(|s| s.to_str().ok())
        .unwrap_or_default()
}
async fn github_hook(
    State((q, source)): State<(Queue, Arc<github::Github>)>,
    h: HeaderMap,
    body: Bytes,
) -> Response {
    accept(
        q,
        source.receive(github::Request {
            body: &body,
            signature: header(&h, "x-hub-signature-256"),
            event: header(&h, "x-github-event"),
        }),
    )
    .await
}
async fn feishu_hook(
    State((q, source)): State<(Queue, Arc<feishu::Feishu>)>,
    h: HeaderMap,
    body: Bytes,
) -> Response {
    accept(
        q,
        source.receive(feishu::Request {
            body: &body,
            signature: header(&h, "x-lark-signature"),
            timestamp: header(&h, "x-lark-request-timestamp"),
            nonce: header(&h, "x-lark-request-nonce"),
            now: store::now(),
        }),
    )
    .await
}
async fn accept(q: Queue, inbound: Result<Inbound, Error>) -> Response {
    match inbound {
        Ok(Inbound::Challenge(proof)) => Json(json!({"challenge":proof})).into_response(),
        Ok(Inbound::Message(e)) => match q.ingest_channel(e).await {
            Ok(_) => StatusCode::OK.into_response(),
            Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        },
        Ok(Inbound::Ignored) => StatusCode::OK.into_response(),
        Err(Error::Unauthorized) => StatusCode::UNAUTHORIZED.into_response(),
        Err(_) => StatusCode::BAD_REQUEST.into_response(),
    }
}

pub(crate) async fn outbound(
    q: Queue,
    host: InstanceHost,
    connection: &'static str,
    sender: Arc<dyn Transport>,
    stop: CancellationToken,
) -> Result<()> {
    while !stop.is_cancelled() {
        let instance = host.clone();
        let next = q.run(move |b| b.claim_send(connection, &instance)).await?;
        if let Some(d) = next {
            let result = sender.post(&d.reply).await;
            if matches!(result, Outcome::Unknown | Outcome::Rejected) {
                eprintln!("Delivery requires inspection: {} {:?}", d.reply.id, result);
            }
            q.run(move |b| {
                let delay = 1i64 << d.attempt.min(8);
                b.queue.settle(&d, result, store::now(), delay)?;
                Ok(())
            })
            .await?;
        } else {
            wait(&stop).await;
        }
    }
    Ok(())
}
