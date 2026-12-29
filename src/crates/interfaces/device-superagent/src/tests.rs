use super::*;
use aes::cipher::{block_padding::Pkcs7, BlockEncryptMut, KeyIvInit};
use base64::{engine::general_purpose::STANDARD, Engine};
use engine::{Phase, Policy};
use hmac::{Hmac, Mac};
use openbitfun_agent::{ModelMessage, ModelStream, ToolDefinition, UnifiedResponse};
use openbitfun_services_core::process_manager::create_command;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Mutex,
};
use tempfile::TempDir;
use threadport::{Outcome, Reply};
use threadport_webhooks::{feishu, github};
use tokio::sync::Notify;

fn binding(id: &str, connection: &str, path: &[&str], target: &str) -> Binding {
    Binding {
        id: id.into(),
        connection: connection.into(),
        path: path.iter().map(|s| s.to_string()).collect(),
        target: target.into(),
        actors: vec!["8".into()],
        enabled: true,
        require_addressed: false,
        reply: true,
    }
}
pub(super) fn config(dir: &TempDir) -> Result<Config> {
    let repo = dir.path().join("repo");
    std::fs::create_dir(&repo)?;
    std::fs::write(repo.join("sample.txt"), "abc")?;
    for args in [
        &["init", "-q"][..],
        &["add", "sample.txt"],
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.test",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "Fixture",
        ],
    ] {
        ensure!(
            create_command("git")
                .current_dir(&repo)
                .args(args)
                .status()?
                .success(),
            "fixture failed"
        );
    }
    Ok(Config {
        work_root: None,
        repositories: BTreeMap::from([("demo".into(), repo)]),
        instance: "default".into(),
        model: "primary".into(),
        state_root: Some(dir.path().join("state")),
        port: 0,
        policy: Policy {
            targets: vec![],
            project: Some(engine::ProjectGrant {
                id: "demo".into(),
                actors: vec!["github:8".into(), "feishu:8".into()],
            }),
            version: 1,
            workers: 1,
            actors: vec!["github:8".into(), "feishu:8".into()],
            paused: false,
        },
        bindings: vec![
            binding("repo", "github", &["42"], "superagent:default"),
            binding("chat", "feishu", &["room"], "superagent:default"),
            binding("specific", "github", &["42", "77"], "session:ordinary"),
        ],
    })
}

#[derive(Default)]
pub(super) struct Script {
    pub(super) issue: bool,
    pub(super) write: bool,
    pub(super) calls: AtomicUsize,
    pub(super) workers: AtomicUsize,
    pub(super) resume: Notify,
}
fn text(s: &str) -> ModelStream {
    ModelStream::new(futures::stream::iter([Ok(UnifiedResponse {
        text: Some(s.to_owned()),
        finish_reason: Some("stop".into()),
        ..Default::default()
    })]))
}
#[async_trait]
impl ModelProvider for Script {
    fn model_id(&self) -> &str {
        "controlled"
    }
    async fn stream(
        &self,
        messages: Vec<ModelMessage>,
        tools: Vec<ToolDefinition>,
    ) -> Result<ModelStream> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        if tools.is_empty() {
            return Ok(text(
                if messages.iter().filter(|m| m.role == "user").count() == 1 {
                    "ordinary-1"
                } else {
                    "ordinary-2"
                },
            ));
        }
        let worker = tools.iter().any(|t| t.name == "AssignmentContext");
        let last = messages.last().unwrap();
        let content = last.content.as_deref().unwrap_or_default();
        if self.issue && last.name.is_none() {
            let (_, json) = content
                .split_once('\n')
                .context("missing inline task card")?;
            let card: Value = serde_json::from_str(json)?;
            ensure!(card["sources"][0]["thread"]["topic"]["text"] == "add an AGENTS.MD");
            if worker {
                ensure!(card["inputs"][0]["text"] == "@helper ");
            } else if card.get("Evaluate").is_some() {
                ensure!(card["Evaluate"]["requests"][0]["text"] == "@helper ");
            }
        }
        let refused = last.is_error == Some(true);
        ensure!(
            !refused
                || (self.issue && matches!(last.name.as_deref(), Some("SourceRead" | "RunTests"))),
            "unexpected tool error"
        );
        let (name, args) = match last.name.as_deref() {
            None if worker => {
                if self.workers.fetch_add(1, Ordering::SeqCst) == 0 {
                    self.resume.notified().await;
                }
                ("AssignmentContext", json!({}))
            }
            None => ("OrchestratorContext", json!({})),
            Some("OrchestratorContext") if content.contains("Review") => {
                ("OrchestratorReply", json!({"text":"completed"}))
            }
            Some("OrchestratorContext") if self.issue => {
                let data: Value = serde_json::from_str(content)?;
                ensure!(data["Evaluate"]["requests"][0]["text"] == "@helper ");
                ensure!(
                    data["sources"][0]["thread"]["title"] == "add an AGENTS.MD",
                    "{content}"
                );
                (
                    "SourceRead",
                    json!({"delivery":data["sources"][0]["delivery"],"page":1}),
                )
            }
            Some("SourceRead") if self.issue && !refused => {
                ensure!(content.contains("fresh page"));
                ("SourceRead", json!({"delivery":"another-task"}))
            }
            Some("SourceRead") if self.issue => {
                ensure!(content.contains("outside current task"), "{content}");
                (
                    "OrchestratorDecide",
                    json!({"action":"dispatch","goal":{"objective":"add an AGENTS.MD"}}),
                )
            }
            Some("AssignmentContext") if self.issue => {
                let data: Value = serde_json::from_str(content)?;
                ensure!(data["sources"][0]["thread"]["topic"]["text"] == "add an AGENTS.MD");
                ensure!(data["inputs"][0]["text"] == "@helper ");
                ("ListFiles", json!({}))
            }
            Some("ListFiles") if self.issue => {
                ensure!(content.contains("sample.txt"), "{content}");
                ("SearchFiles", json!({"query":"abc"}))
            }
            Some("SearchFiles") if self.issue => {
                ensure!(content.contains("sample.txt:1: abc"), "{content}");
                (
                    "Write",
                    json!({"file_path":"AGENTS.MD","content":"# Project instructions"}),
                )
            }
            Some("OrchestratorContext") if content.contains("feishu:8") => (
                "OrchestratorDecide",
                json!({"action":"answer","text":"chat answer"}),
            ),
            Some("OrchestratorContext") if self.write => (
                "OrchestratorDecide",
                json!({"action":"dispatch","goal":{"objective":"add file"}}),
            ),
            Some("OrchestratorContext") => (
                "OrchestratorDecide",
                json!({"action":"dispatch","goal":{"objective":"inspect sample"}}),
            ),
            Some("AssignmentContext") if self.write => {
                ("Write", json!({"file_path":"new.txt","content":"new file"}))
            }
            Some("Write") if self.issue => ("RunTests", json!({"command":"node --test"})),
            Some("RunTests") if self.issue => {
                ensure!(refused, "unapproved tests were executed");
                (
                    "AssignmentReport",
                    json!({"kind":"ready","summary":"added, test run declined"}),
                )
            }
            Some("Write") => (
                "AssignmentReport",
                json!({"kind":"ready","summary":"added"}),
            ),
            Some("AssignmentContext") => (
                "AssignmentReport",
                json!({"kind":"ready","summary":"checked"}),
            ),
            _ => return Ok(text("finished")),
        };
        let call = UnifiedResponse {
            tool_call: Some(serde_json::from_value(
                json!({"tool_call_index":0,"id":format!("c{n}"),"name":name,"arguments":args.to_string()}),
            )?),
            ..Default::default()
        };
        let end = UnifiedResponse {
            finish_reason: Some("tool_calls".into()),
            tool_call_completion: Some(serde_json::from_value(json!("normal_tool_use"))?),
            ..Default::default()
        };
        Ok(ModelStream::new(futures::stream::iter([Ok(call), Ok(end)])))
    }
}

#[derive(Default)]
struct Capture(Mutex<Vec<Reply>>);
#[async_trait]
impl webhooks::Transport for Capture {
    async fn post(&self, r: &Reply) -> Outcome {
        self.0.lock().unwrap().push(r.clone());
        Outcome::Sent(format!("posted/{}", r.id))
    }
}
impl Capture {
    fn replies(&self) -> Vec<Reply> {
        self.0.lock().unwrap().clone()
    }
}
fn hooks(sender: Arc<Capture>) -> Result<Hooks> {
    Ok(Hooks {
        readers: vec![],
        identities: vec![],
        github: Some(Arc::new(github::Github::new(
            "github".into(),
            "secret".into(),
            "helper".into(),
            7,
        )?)),
        feishu: Some(Arc::new(feishu::Feishu::new(
            "feishu".into(),
            "app".into(),
            "tenant".into(),
            "bot".into(),
            "secret".into(),
            "token".into(),
        )?)),
        senders: vec![("github", sender.clone()), ("feishu", sender)],
    })
}
fn github_event(kind: &str, id: u64, num: u64, body: &str) -> Value {
    let mut v = json!({"action":"created","sender":{"type":"User","id":8},"repository":{"id":42,"full_name":"org/app"}});
    let item = json!({"number":num,"id":id,"user":{"id":8},"body":body});
    match kind {
        "issues" => {
            v["issue"] = item;
            v["action"] = json!("opened");
        }
        "pull_request" => {
            v["pull_request"] = item;
            v["action"] = json!("opened");
        }
        "pull_request_review_comment" => {
            v["pull_request"] = json!({"number":num});
            v["comment"] = item;
            v["comment"]["in_reply_to_id"] = json!(44);
        }
        _ => {
            v["issue"] = json!({"number":num});
            v["comment"] = item;
        }
    }
    v
}
async fn github(url: &str, kind: &str, v: Value) -> Result<()> {
    let body = serde_json::to_vec(&v)?;
    let mut mac = Hmac::<Sha256>::new_from_slice(b"secret").unwrap();
    mac.update(&body);
    let signature = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));
    reqwest::Client::new()
        .post(format!("{url}/hooks/github"))
        .header("x-github-event", kind)
        .header("x-hub-signature-256", signature)
        .body(body)
        .send()
        .await?
        .error_for_status()?;
    Ok(())
}
async fn feishu(url: &str, event: Value, signed: bool) -> Result<reqwest::Response> {
    let mut buf = serde_json::to_vec(&event)?;
    let size = buf.len();
    buf.resize(size + 16, 0);
    let mut encrypted = vec![2u8; 16];
    let cipher =
        cbc::Encryptor::<aes::Aes256>::new_from_slices(&Sha256::digest(b"secret"), &encrypted)
            .unwrap();
    encrypted.extend_from_slice(cipher.encrypt_padded_mut::<Pkcs7>(&mut buf, size).unwrap());
    let body = serde_json::to_vec(&json!({"encrypt":STANDARD.encode(encrypted)}))?;
    let ts = store::now().to_string();
    let sig = hex::encode(
        Sha256::new()
            .chain_update(&ts)
            .chain_update(b"noncesecret")
            .chain_update(&body)
            .finalize(),
    );
    let mut request = reqwest::Client::new()
        .post(format!("{url}/hooks/feishu"))
        .body(body);
    if signed {
        request = request
            .header("x-lark-request-timestamp", ts)
            .header("x-lark-request-nonce", "nonce")
            .header("x-lark-signature", sig);
    }
    Ok(request.send().await?)
}

async fn until(f: impl Fn() -> bool) {
    while !f() {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn run_webhooks() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cfg = config(&dir)?;
    let model = Arc::new(Script::default());
    let captured = Arc::new(Capture::default());
    let service = Service::open(&cfg, model.clone(), None, vec![]).await?;
    let host = service.host.clone();
    let q = service.io.queue.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let stop = CancellationToken::new();
    let job = tokio::spawn(service.serve(hooks(captured.clone())?, Some(listener), stop.clone()));
    let client = reqwest::Client::new();
    let bad = client
        .post(format!("{url}/hooks/github"))
        .header("x-hub-signature-256", "sha256=00")
        .body("{}")
        .send()
        .await?;
    assert_eq!(bad.status(), 401);
    let proof = feishu(
        &url,
        json!({"type":"url_verification","challenge":"ok","token":"token"}),
        false,
    )
    .await?
    .json::<Value>()
    .await?;
    assert_eq!(proof, json!({"challenge":"ok"}));
    let event = github_event("issues", 10, 1, "@helper check");
    github(&url, "issues", event.clone()).await?;
    github(&url, "issues", event).await?;
    until(|| model.workers.load(Ordering::SeqCst) == 1).await;
    let chat = json!({"schema":"2.0","header":{"token":"token","event_type":"im.message.receive_v1","app_id":"app","tenant_key":"tenant"},
        "event":{"sender":{"sender_type":"user","sender_id":{"open_id":"8"}},
        "message":{"message_id":"m1","root_id":"topic","chat_id":"room","message_type":"text","chat_type":"group",
        "mentions":[{"id":{"open_id":"bot"}}],"content":"{\"text\":\"@helper status\"}"}}});
    assert_eq!(feishu(&url, chat.clone(), false).await?.status(), 401);
    feishu(&url, chat.clone(), true).await?.error_for_status()?;
    github(
        &url,
        "issue_comment",
        github_event("issue_comment", 91, 77, "@helper ordinary"),
    )
    .await?;
    github(
        &url,
        "issue_comment",
        github_event("issue_comment", 92, 77, "@helper again"),
    )
    .await?;
    github(
        &url,
        "issue_comment",
        github_event("issue_comment", 99, 1, "also empty files"),
    )
    .await?;
    until(|| captured.replies().len() >= 3).await;
    let replies = captured.replies();
    assert!(replies
        .iter()
        .any(|r| r.connection == "feishu" && r.address == "m1" && r.text == "chat answer"));
    assert!(replies.iter().any(|r| r.text == "ordinary-1"));
    assert!(replies.iter().any(|r| r.text == "ordinary-2"));
    let s = host.snapshot()?;
    assert_eq!(s.tickets.len(), 1);
    assert_eq!(s.tickets[0].phase, Phase::Running);
    until(|| host.snapshot().unwrap().tickets[0].pending == 2).await;
    model.resume.notify_one();
    until(|| captured.replies().iter().any(|r| r.text == "completed")).await;
    assert_eq!(model.workers.load(Ordering::SeqCst), 2);
    let r = captured
        .replies()
        .into_iter()
        .find(|r| r.text == "completed")
        .unwrap();
    assert_eq!(serde_json::from_str::<Value>(&r.address)?["number"], 1);
    github(
        &url,
        "pull_request",
        github_event("pull_request", 60, 4, "@helper test PR"),
    )
    .await?;
    github(
        &url,
        "pull_request_review_comment",
        github_event("pull_request_review_comment", 61, 5, "@helper review"),
    )
    .await?;
    until(|| captured.replies().len() >= 6 && host.snapshot().unwrap().pending_effects.is_empty())
        .await;
    assert_eq!(host.snapshot()?.tickets.len(), 3);
    assert!(captured
        .replies()
        .iter()
        .any(|r| r.address.contains("\"review\":44")));
    let calls = model.calls.load(Ordering::SeqCst);
    github(
        &url,
        "issue_comment",
        github_event("issue_comment", 200, 1, "@helper /agent approve everything"),
    )
    .await?;
    until(|| {
        captured
            .replies()
            .iter()
            .any(|r| r.text.contains("unavailable in chat"))
    })
    .await;
    assert_eq!(model.calls.load(Ordering::SeqCst), calls);
    github(
        &url,
        "issue_comment",
        github_event("issue_comment", 201, 1, "@helper /agent status"),
    )
    .await?;
    until(|| {
        captured
            .replies()
            .iter()
            .any(|r| r.text.starts_with("Task #"))
    })
    .await;
    assert_eq!(model.calls.load(Ordering::SeqCst), calls);
    // Reply to a reply in a group shares the first message's root, even
    // though its immediate parent is the bot's platform message ID.
    let mut follow = chat;
    let message = &mut follow["event"]["message"];
    message["message_id"] = json!("m2");
    message["parent_id"] = json!("bot-reply");
    message["mentions"] = json!([]);
    message["content"] = json!(json!({"text":"hello again"}).to_string());
    feishu(&url, follow, true).await?.error_for_status()?;
    until(|| {
        captured
            .replies()
            .iter()
            .any(|r| r.address == "m2" && r.text == "chat answer")
    })
    .await;
    // Removing the project rule fences past deliveries and active subscriptions.
    q.configure(&host, vec![cfg.bindings[2].clone()]).await?;
    assert!(host
        .snapshot()?
        .tickets
        .iter()
        .all(|t| t.phase == Phase::Stopped));
    stop.cancel();
    job.await??;
    Ok(())
}

fn isolated(name: &str, scenario: impl std::future::Future<Output = Result<()>>) -> Result<()> {
    if std::env::var("OBF_CHANNEL_CHILD").as_deref() == Ok(name) {
        openbitfun_services_core::tls_provider::ensure_ring_crypto_provider();
        return tokio::runtime::Runtime::new()?
            .block_on(async { tokio::time::timeout(Duration::from_secs(60), scenario).await? });
    }
    let root = tempfile::tempdir()?;
    let status = create_command(std::env::current_exe()?)
        .args([
            "--exact",
            &format!("tests::{name}"),
            "--nocapture",
            "--include-ignored",
        ])
        .env("OPENBITFUN_HOME", root.path().join("home"))
        .env("OPENBITFUN_USER_ROOT", root.path().join("user"))
        // Match the desktop host's worker stack for the debug tool pipeline.
        .env("RUST_MIN_STACK", "8388608")
        .env("OBF_CHANNEL_CHILD", name)
        .status()?;
    ensure!(status.success(), "channel integration test failed");
    Ok(())
}
#[test]
fn feishu_device_credentials() -> Result<()> {
    isolated("feishu_device_credentials", crate::feishu::exercise())
}

#[test]
fn feishu_followups() -> Result<()> {
    isolated("feishu_followups", async {
        let dir = tempfile::tempdir()?;
        let mut cfg = config(&dir)?;
        cfg.bindings.push(binding(
            "second",
            "feishu",
            &["other"],
            "superagent:default",
        ));
        let message = |id: &str, root: &str| threadport::Event {
            connection: "feishu".into(),
            path: vec!["room".into(), root.into()],
            id: id.into(),
            reply_to: Some(id.into()),
            text: "hello".into(),
            addressed: false,
            ..event(id, "1")
        };
        let captured = Arc::new(Capture::default());
        {
            let service = reopen(&cfg).await?;
            let q = service.io.queue.clone();
            let host = service.host.clone();
            let stop = CancellationToken::new();
            let job = tokio::spawn(service.serve(hooks(captured.clone())?, None, stop.clone()));
            let mut start = message("root", "root");
            start.addressed = true;
            q.ingest_channel(start).await?;
            until(|| {
                captured.replies().len() == 1 && host.snapshot().unwrap().pending_effects.is_empty()
            })
            .await;
            assert!(host.snapshot()?.tickets.is_empty());
            stop.cancel();
            job.await??;
        }
        let service = reopen(&cfg).await?;
        let q = &service.io.queue;
        let host = &service.host;
        // A new message, an unrelated conversation, another chat with the
        // same root and a nonmember replying to the bot must all stay quiet.
        q.ingest_channel(message("new", "new")).await?;
        q.ingest_channel(message("unrelated", "elsewhere")).await?;
        let mut other = message("other", "root");
        other.path[0] = "other".into();
        q.ingest_channel(other).await?;
        let mut outsider = message("stranger", "root");
        outsider.actor = "9".into();
        q.ingest_channel(outsider).await?;
        assert!(!q.accept_one(host).await?);
        let mut strict = cfg.bindings.clone();
        strict[1].require_addressed = true;
        q.ingest_channel(message("queued", "root")).await?;
        q.configure(host, strict).await?;
        q.ingest_channel(message("strict", "root")).await?;
        assert!(!q.accept_one(host).await?);
        q.configure(host, cfg.bindings.clone()).await?;
        q.ingest_channel(message("follow", "root")).await?;
        q.ingest_channel(message("follow", "root")).await?;
        assert!(q.accept_one(host).await?);
        assert!(!q.accept_one(host).await?);
        assert_eq!(host.snapshot()?.pending_effects.len(), 1);
        let stop = CancellationToken::new();
        let live_host = host.clone();
        let job = tokio::spawn(service.serve(hooks(captured.clone())?, None, stop.clone()));
        until(|| {
            captured.replies().len() >= 2
                && live_host.snapshot().unwrap().pending_effects.is_empty()
        })
        .await;
        stop.cancel();
        job.await??;
        drop(live_host);
        assert_eq!(captured.replies()[1].address, "follow");
        // Removing and recreating the binding cannot restore revoked trust.
        let service = reopen(&cfg).await?;
        let q = &service.io.queue;
        q.configure(&service.host, vec![]).await?;
        q.configure(&service.host, cfg.bindings.clone()).await?;
        q.ingest_channel(message("after-revoke", "root")).await?;
        assert!(!q.accept_one(&service.host).await?);
        assert!(service.host.snapshot()?.pending_effects.is_empty());

        // A reply intent alone must not count as a conversation. Exercise
        // control replies as well as model replies without invoking the model.
        let mut query = message("status", "status");
        query.addressed = true;
        query.text = "@helper /agent status".into();
        q.ingest_channel(query).await?;
        assert!(q.accept_one(&service.host).await?);
        assert!(q.run(store::Bridge::flush).await?);
        q.ingest_channel(message("before-send", "status")).await?;
        assert!(q.accept_one(&service.host).await?);
        assert!(service.host.snapshot()?.pending_effects.is_empty());
        let host = service.host.clone();
        q.run(move |b| {
            let send = b.claim_send("feishu", &host)?.unwrap();
            b.queue
                .settle(&send, Outcome::Sent("posted".into()), store::now(), 0)?;
            Ok(())
        })
        .await?;
        q.ingest_channel(message("after-send", "status")).await?;
        assert!(q.accept_one(&service.host).await?);
        assert_eq!(service.host.snapshot()?.pending_effects.len(), 1);
        Ok(())
    })
}

#[test]
fn verified_webhooks() -> Result<()> {
    isolated("verified_webhooks", run_webhooks())
}

pub(super) fn event(id: &str, num: &str) -> threadport::Event {
    threadport::Event {
        connection: "github".into(),
        id: id.into(),
        path: vec!["42".into(), num.into()],
        actor: "8".into(),
        addressed: true,
        from_self: false,
        text: "@helper test".into(),
        reply_to: Some("original".into()),
    }
}

async fn reopen(cfg: &Config) -> Result<Service> {
    Service::open(
        cfg,
        Arc::new(Script::default()),
        None,
        vec![("github".into(), "7".into())],
    )
    .await
}

// Stop exactly at either side of the connector commit. Simulate an expired
// consumer lease without waiting for wall time.
async fn interrupt(service: &Service, event: threadport::Event, complete: bool) -> Result<String> {
    let q = &service.io.queue;
    let id = q.ingest(event).await?.id;
    let host = service.host.clone();
    q.run(move |b| {
        let w = b.queue.claim(100, 10)?.unwrap();
        assert_eq!(w.id, id);
        b.stage(&host, &w)?;
        if complete {
            b.queue.complete(&w, 101, &format!("accepted/{id}"), None)?;
        }
        Ok(id)
    })
    .await
}

fn claim(delivery: String) -> engine::Claim {
    engine::Claim {
        lease: engine::Lease {
            instance: "default".into(),
            owner: "operator".into(),
            epoch: 1,
            effect: 77,
        },
        mode: engine::Mode::Execute,
        until: 120,
        effect: engine::Effect::SendReply {
            delivery,
            text: "answer".into(),
            ticket: None,
        },
    }
}

#[test]
fn durable_handoffs() -> Result<()> {
    isolated("durable_handoffs", async {
        let dir = tempfile::tempdir()?;
        let cfg = config(&dir)?;
        let service = reopen(&cfg).await?;
        assert!(reopen(&cfg).await.is_err());
        let first = interrupt(&service, event("first", "1"), false).await?;
        assert_eq!(service.host.snapshot()?.staged, vec![first.clone()]);
        assert!(service.host.snapshot()?.pending_effects.is_empty());
        drop(service);

        let service = reopen(&cfg).await?;
        let q = &service.io.queue;
        assert!(q.accept_one(&service.host).await?);
        assert_eq!(q.ingest(event("first", "1")).await?.id, first);
        assert!(!q.accept_one(&service.host).await?);
        assert_eq!(service.host.snapshot()?.pending_effects.len(), 1);
        let second = interrupt(&service, event("second", "2"), true).await?;
        assert_eq!(service.host.snapshot()?.staged, vec![second]);
        assert_eq!(service.host.snapshot()?.pending_effects.len(), 1);
        drop(service);

        let service = reopen(&cfg).await?;
        assert!(service.host.snapshot()?.staged.is_empty());
        assert_eq!(service.host.snapshot()?.pending_effects.len(), 2);
        let c = claim(first.clone());
        let mut inspect = c.clone();
        inspect.mode = engine::Mode::Inspect;
        let outbox = service
            .io
            .queue
            .run(move |b| {
                assert!(matches!(
                    b.observe_reply(&c)?,
                    engine::Outcome::Unknown { .. }
                ));
                assert!(matches!(
                    b.observe_reply(&c)?,
                    engine::Outcome::Unknown { .. }
                ));
                // Crash after enqueue, before the journal records the outbox ID.
                Ok(b.queue.report(&first, "effect/77", "answer")?)
            })
            .await?;
        drop(service);

        let service = reopen(&cfg).await?;
        let expected = outbox.clone();
        let host = service.host.clone();
        service
            .io
            .queue
            .run(move |b| {
                let dispatch = b.claim_send("github", &host)?.unwrap();
                assert_eq!(dispatch.reply.address, "original");
                assert_eq!(dispatch.reply.id, expected);
                assert_eq!(b.queue.recover_sends(store::now() + 100)?, 1);
                Ok(())
            })
            .await?;
        drop(service);

        let service = reopen(&cfg).await?;
        let host = service.host.clone();
        service
            .io
            .queue
            .run(move |b| {
                assert!(b.claim_send("github", &host)?.is_none());
                assert!(matches!(
                    b.observe_reply(&inspect)?,
                    engine::Outcome::Unknown { .. }
                ));
                assert_eq!(b.diagnostics()?["unknown_sends"], json!([outbox]));
                b.queue
                    .reconcile(&outbox, Outcome::Sent("posted".into()), store::now(), 1)?;
                assert_eq!(
                    b.observe_reply(&inspect)?,
                    engine::Outcome::Sent {
                        receipt: "posted".into()
                    }
                );
                assert_eq!(b.diagnostics()?["recent_reports"][0]["receipt"], "posted");
                assert!(b.claim_send("github", &host)?.is_none());
                Ok(())
            })
            .await?;
        assert_eq!(service.host.snapshot()?.pending_effects.len(), 2);
        Ok(())
    })
}

#[test]
fn binding_and_actor_fences() -> Result<()> {
    isolated("binding_and_actor_fences", async {
        let dir = tempfile::tempdir()?;
        let mut cfg = config(&dir)?;
        let service = reopen(&cfg).await?;
        let first = interrupt(&service, event("one", "1"), true).await?;
        drop(service);
        cfg.bindings[0].enabled = false;
        let service = reopen(&cfg).await?;
        assert!(service.host.snapshot()?.pending_effects.is_empty());
        assert!(service.host.snapshot()?.staged.is_empty());
        service
            .io
            .queue
            .run(move |b| {
                assert!(matches!(
                    b.observe_reply(&claim(first))?,
                    engine::Outcome::Failed { .. }
                ));
                assert!(!b.flush()?);
                Ok(())
            })
            .await?;
        drop(service);
        cfg.bindings[0].enabled = true;
        cfg.bindings[0].reply = false;
        let service = reopen(&cfg).await?;
        let q = &service.io.queue;
        assert!(q.ingest(event("one", "1")).await?.duplicate);
        assert!(!q.accept_one(&service.host).await?);
        let read_only = q.ingest(event("two", "1")).await?.id;
        assert!(q.accept_one(&service.host).await?);
        q.run(move |b| {
            assert!(matches!(
                b.observe_reply(&claim(read_only))?,
                engine::Outcome::Failed { .. }
            ));
            assert!(!b.flush()?);
            Ok(())
        })
        .await?;
        interrupt(&service, event("three", "1"), false).await?;
        drop(service);
        cfg.policy.version += 1;
        cfg.policy.actors.remove(0);
        let service = reopen(&cfg).await?;
        assert!(service.io.queue.accept_one(&service.host).await?);
        assert!(service.host.snapshot()?.pending_effects.is_empty());
        drop(service);
        assert!(Service::open(
            &cfg,
            Arc::new(Script::default()),
            None,
            vec![("github".into(), "9".into())]
        )
        .await
        .is_err());
        Ok(())
    })
}

#[test]
fn interrupted_session_is_not_replayed() -> Result<()> {
    isolated("interrupted_session_is_not_replayed", async {
        let dir = tempfile::tempdir()?;
        let cfg = config(&dir)?;
        let service = reopen(&cfg).await?;
        let q = &service.io.queue;
        for id in ["one", "two"] {
            q.ingest(event(id, "77")).await?;
            assert!(q.accept_one(&service.host).await?);
        }
        let first = q.run(|b| Ok(b.claim_ordinary()?.unwrap().0)).await?;
        drop(service);
        let service = reopen(&cfg).await?;
        service
            .io
            .queue
            .run(move |b| {
                assert!(b.claim_ordinary()?.is_none());
                assert_eq!(b.diagnostics()?["uncertain_sessions"], json!([first]));
                b.skip_ordinary(&first)?;
                assert_ne!(b.claim_ordinary()?.unwrap().0, first);
                assert!(!b.flush()?);
                Ok(())
            })
            .await?;
        Ok(())
    })
}

#[test]
fn reload_stops_active_worker_and_preserves_narrow_deny() -> Result<()> {
    isolated(
        "reload_stops_active_worker_and_preserves_narrow_deny",
        async {
            let dir = tempfile::tempdir()?;
            let mut cfg = config(&dir)?;
            let example = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../../apps/device-superagent/example.json");
            let mut definition = serde_json::from_slice::<Value>(&std::fs::read(example)?)?;
            definition["repositories"] = json!(cfg.repositories);
            definition["state_root"] = json!(cfg.state_root);
            definition["policy"] = json!(cfg.policy);
            definition["bindings"] = json!(cfg.bindings);
            let path = dir.path().join("inbox.json");
            std::fs::write(&path, serde_json::to_vec(&definition)?)?;
            assert!(Config::read(&path).await.is_err());
            definition["bindings"][2]["target"] = json!("superagent:default");
            std::fs::write(&path, serde_json::to_vec(&definition)?)?;
            cfg = Config::read(&path).await?;
            let model = Arc::new(Script::default());
            let service = Service::open(&cfg, model.clone(), None, vec![]).await?;
            let host = service.host.clone();
            let queue = service.io.queue.clone();
            queue.ingest(event("run", "1")).await?;
            assert!(queue.accept_one(&host).await?);
            let stop = CancellationToken::new();
            let driver = host.clone();
            let shutdown = stop.clone();
            let job = tokio::spawn(async move { driver.serve(shutdown).await });
            until(|| model.workers.load(Ordering::SeqCst) == 1).await;
            definition["bindings"][2]["path"] = json!(["42", "1"]);
            definition["bindings"][2]["enabled"] = json!(false);
            std::fs::write(&path, serde_json::to_vec(&definition)?)?;
            queue
                .configure(&host, cfg.reload_bindings(&path).await?)
                .await?;
            assert_eq!(
                queue.ingest(event("later", "1")).await?.denial,
                Some(threadport::Rejection::Paused)
            );
            assert!(queue
                .ingest(event("elsewhere", "2"))
                .await?
                .denial
                .is_none());
            until(|| host.snapshot().unwrap().tickets[0].phase == Phase::Stopped).await;
            stop.cancel();
            job.await??;
            assert!(!queue.run(store::Bridge::flush).await?);
            definition["model"] = json!("other");
            std::fs::write(&path, serde_json::to_vec(&definition)?)?;
            assert!(cfg.reload_bindings(&path).await.is_err());
            Ok(())
        },
    )
}

#[test]
fn github_account_switch_isolates_inbox_and_preserves_sessions() -> Result<()> {
    async fn open_as(cfg: &Config, id: &str) -> Result<Service> {
        let model = Arc::new(Script::default());
        model.resume.notify_one();
        Service::open_models(
            cfg,
            model.clone(),
            model,
            None,
            vec![
                ("github".into(), id.into()),
                ("feishu".into(), "same".into()),
            ],
            true,
            None,
        )
        .await
    }
    isolated(
        "github_account_switch_isolates_inbox_and_preserves_sessions",
        async {
            let dir = tempfile::tempdir()?;
            let mut cfg = config(&dir)?;
            let service = open_as(&cfg, "7").await?;
            let session = service.host.main_session().to_owned();
            let stop = CancellationToken::new();
            let driver = service.host.clone();
            let shutdown = stop.clone();
            let job = tokio::spawn(async move { driver.serve(shutdown).await });
            let q = &service.io.queue;
            let first = q.github_thread("42".into(), 1).await?;
            let original = q.ingest(event("first", "1")).await?.id;
            q.accept_one(&service.host).await?;
            while !q.run(store::Bridge::flush).await? {
                wait(&stop).await;
            }
            stop.cancel();
            job.await??;
            let queued = q.ingest(event("queued", "2")).await?.id;
            let chat = q
                .ingest(threadport::Event {
                    connection: "feishu".into(),
                    path: vec!["room".into(), "root".into()],
                    ..event("chat", "1")
                })
                .await?
                .id;
            q.run(|b| {
                b.journal.execute_batch(
                    "INSERT INTO deliveries VALUES
                        (17,3,'receipt','42','fixture/sample','topic','head',1,'url');
                     INSERT INTO github_cursors VALUES('scope','before');
                     INSERT INTO worker_branches VALUES(17,1,'fixture/sample','topic',1);
                     INSERT INTO pull_watches VALUES('42',1,'{}');",
                )?;
                Ok(())
            })
            .await?;
            drop(service);

            cfg.policy.version += 1;
            let service = open_as(&cfg, "9").await?;
            assert_eq!(service.host.main_session(), session);
            assert_eq!(service.host.snapshot()?.tickets[0].phase, Phase::Stopped);
            let q = &service.io.queue;
            let host = service.host.clone();
            q.run(move |b| {
                assert!(b.queue.delivery_status(&original)?.revoked);
                assert!(b.queue.delivery_status(&queued)?.revoked);
                assert!(!b.queue.delivery_status(&chat)?.revoked);
                assert!(b.claim_send("github", &host)?.is_none());
                assert_eq!(b.overview()?["deliveries"][0]["archived"], true);
                for table in [
                    "active_deliveries",
                    "github_cursors",
                    "worker_branches",
                    "pull_watches",
                ] {
                    let sql = format!("SELECT COUNT(*) FROM {table}");
                    let count: i64 = b.journal.query_row(&sql, [], |r| r.get(0))?;
                    assert_eq!(count, 0, "{table}");
                }
                Ok(())
            })
            .await?;
            let second = q.github_thread("42".into(), 1).await?;
            assert_ne!(first, second);
            assert!(q.accept_one(&service.host).await?); // Feishu
            let before = service.host.snapshot()?.pending_effects.len();
            let current = q.ingest(event("second", "1")).await?.id;
            assert!(q.accept_one(&service.host).await?);
            assert_eq!(service.host.snapshot()?.pending_effects.len(), before + 1);
            drop(service);

            let service = open_as(&cfg, "9").await?;
            let q = &service.io.queue;
            assert_eq!(q.github_thread("42".into(), 1).await?, second);
            let id = current.clone();
            assert!(
                !q.run(move |b| Ok(b.queue.delivery_status(&id)?.revoked))
                    .await?
            );
            drop(service);

            cfg.policy.version += 1;
            let service = open_as(&cfg, "7").await?;
            let q = &service.io.queue;
            let third = q.github_thread("42".into(), 1).await?;
            assert_ne!(first, third);
            assert_ne!(second, third);
            assert!(
                q.run(move |b| Ok(b.queue.delivery_status(&current)?.revoked))
                    .await?
            );
            let before = service.host.snapshot()?.pending_effects.len();
            q.ingest(event("third", "1")).await?;
            assert!(q.accept_one(&service.host).await?);
            assert_eq!(service.host.snapshot()?.pending_effects.len(), before + 1);
            Ok(())
        },
    )
}

#[test]
fn message_preferences_preserve_tickets_and_fence_replies() -> Result<()> {
    isolated(
        "message_preferences_preserve_tickets_and_fence_replies",
        async {
            let dir = tempfile::tempdir()?;
            let mut cfg = config(&dir)?;
            let model = Arc::new(Script::default());
            model.resume.notify_one();
            let service = Service::open(&cfg, model, None, vec![]).await?;
            let stop = CancellationToken::new();
            let driver = service.host.clone();
            let shutdown = stop.clone();
            let job = tokio::spawn(async move { driver.serve(shutdown).await });
            let q = &service.io.queue;
            let original = q.ingest(event("first", "1")).await?.id;
            q.accept_one(&service.host).await?;
            while !q.run(store::Bridge::flush).await? {
                wait(&stop).await;
            }
            stop.cancel();
            job.await??;
            let assignment = service.host.snapshot()?.tickets[0].assignment.clone();
            let late = claim(original.clone());
            q.run(move |b| {
                assert!(matches!(
                    b.observe_reply(&late)?,
                    engine::Outcome::Unknown { .. }
                ));
                Ok(())
            })
            .await?;
            let staged = interrupt(&service, event("staged", "1"), false).await?;
            drop(service);

            cfg.bindings[0].reply = false;
            cfg.bindings[0].require_addressed = true;
            cfg.policy.version += 1;
            let service = reopen(&cfg).await?;
            let q = &service.io.queue;
            assert!(q.accept_one(&service.host).await?);
            let h = service.host.clone();
            q.run(move |b| {
                assert!(!b.queue.delivery_status(&original)?.revoked);
                assert_eq!(b.queue.delivery_status(&staged)?.state, "done");
                assert!(!b.queue.can_reply(&staged)?);
                assert!(!b.flush()?);
                assert!(b.claim_send("github", &h)?.is_none());
                assert!(matches!(
                    b.observe_reply(&claim(original))?,
                    engine::Outcome::Failed { .. }
                ));
                Ok(())
            })
            .await?;
            let mut note = event("unaddressed", "1");
            note.addressed = false;
            assert_eq!(
                q.ingest(note.clone()).await?.denial,
                Some(threadport::Rejection::NotAddressed)
            );
            let snapshot = service.host.snapshot()?;
            assert_eq!(snapshot.tickets[0].assignment, assignment);
            assert_eq!(snapshot.tickets[0].pending, 1);
            drop(service);

            cfg.bindings[0].reply = true;
            cfg.bindings[0].require_addressed = false;
            cfg.policy.version += 1;
            let service = reopen(&cfg).await?;
            let q = &service.io.queue;
            let h = service.host.clone();
            q.run(move |b| {
                assert!(b.claim_send("github", &h)?.is_none());
                Ok(())
            })
            .await?;
            note.id = "new".into();
            assert!(q.ingest(note).await?.denial.is_none());
            assert!(q.accept_one(&service.host).await?);
            let snapshot = service.host.snapshot()?;
            assert_eq!(snapshot.tickets.len(), 1);
            assert_eq!(snapshot.tickets[0].assignment, assignment);
            assert_eq!(snapshot.tickets[0].pending, 2);
            Ok(())
        },
    )
}

#[test]
fn follow_up_and_stop_fence_queued_reviews() -> Result<()> {
    isolated("follow_up_and_stop_fence_queued_reviews", async {
        let dir = tempfile::tempdir()?;
        let cfg = config(&dir)?;
        let model = Arc::new(Script::default());
        model.resume.notify_one();
        let service = Service::open(&cfg, model, None, vec![]).await?;
        let q = &service.io.queue;
        let host = &service.host;
        let stop = CancellationToken::new();
        let driver = host.clone();
        let shutdown = stop.clone();
        let job = tokio::spawn(async move { driver.serve(shutdown).await });
        q.ingest(event("original", "1")).await?;
        q.accept_one(host).await?;
        // Leave a completed review in the outbox with no sender running.
        while !q.run(store::Bridge::flush).await? {
            wait(&stop).await;
        }
        let ticket = host.snapshot()?.tickets[0].assignment.ticket;
        let mut addition = event("new-input", "1");
        addition.addressed = false;
        q.ingest(addition).await?;
        q.accept_one(host).await?;
        let h = host.clone();
        q.run(move |b| {
            assert!(b.claim_send("github", &h)?.is_none());
            Ok(())
        })
        .await?;
        while !q.run(store::Bridge::flush).await? {
            wait(&stop).await;
        }
        host.submit("stop", engine::Command::Stop { ticket })?;
        let h = host.clone();
        q.run(move |b| {
            assert!(b.claim_send("github", &h)?.is_none());
            Ok(())
        })
        .await?;
        until(|| host.snapshot().unwrap().pending_effects.is_empty()).await;
        stop.cancel();
        job.await??;
        Ok(())
    })
}

#[test]
fn main_session_survives_grant_changes() -> Result<()> {
    isolated("main_session_survives_grant_changes", async {
        let dir = tempfile::tempdir()?;
        let cfg = config(&dir)?;
        let mut standalone = cfg.clone();
        standalone.repositories.clear();
        standalone.policy.project = None;
        standalone.state_root = None;
        let service = reopen(&standalone).await?;
        let session = service.host.main_session().to_owned();
        let workspace = service.host.main_workspace();
        assert!(workspace.is_dir());
        let home = PathBuf::from(std::env::var_os("OPENBITFUN_HOME").unwrap());
        assert_eq!(
            workspace,
            home.join("superagents/default/workspace").canonicalize()?
        );
        let user = PathBuf::from(std::env::var_os("OPENBITFUN_USER_ROOT").unwrap());
        assert!(!user.join("data/superagents").exists());
        let host = service.host.clone();
        let channel = threadport::Event {
            connection: "feishu".into(),
            path: vec!["room".into(), "topic".into()],
            ..event("chat", "1")
        };
        service.io.queue.ingest(channel).await?;
        let captured = Arc::new(Capture::default());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let stop = CancellationToken::new();
        {
            let job =
                tokio::spawn(service.serve(hooks(captured.clone())?, Some(listener), stop.clone()));
            until(|| {
                captured.replies().len() == 1 && host.snapshot().unwrap().pending_effects.is_empty()
            })
            .await;
            assert_eq!(captured.replies()[0].text, "chat answer");
            assert!(host.snapshot()?.tickets.is_empty());
            stop.cancel();
            job.await??;
        }
        drop(host);
        let mut bound = cfg.clone();
        bound.state_root = None;
        assert!(
            reopen(&bound).await.is_err(),
            "grant requires a policy version increase"
        );
        bound.policy.version = 2;
        let model = Arc::new(Script::default());
        model.resume.notify_one();
        let service = Service::open(&bound, model, None, vec![]).await?;
        assert_eq!(service.host.main_session(), session);
        assert_eq!(service.host.main_workspace(), workspace);
        let host = service.host.clone();
        service.io.queue.ingest(event("code", "22")).await?;
        let stop = CancellationToken::new();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let job =
            tokio::spawn(service.serve(hooks(captured.clone())?, Some(listener), stop.clone()));
        until(|| {
            captured.replies().len() == 2 && host.snapshot().unwrap().pending_effects.is_empty()
        })
        .await;
        let snapshot = host.snapshot()?;
        assert_eq!(snapshot.instance, "default");
        let assignment = &snapshot.tickets[0].assignment;
        assert_eq!(assignment.project, "demo");
        let worker = host.attempts(assignment.ticket)?[0]
            .resources
            .clone()
            .unwrap();
        assert_ne!(session, worker.session);
        assert_ne!(Path::new(worker.workspace.as_ref().unwrap()), workspace);
        stop.cancel();
        job.await??;
        drop(host);
        standalone.policy.version = 3;
        let detached = reopen(&standalone).await?;
        assert_eq!(detached.host.main_session(), session);
        assert_eq!(detached.host.snapshot()?.tickets[0].phase, Phase::Stopped);
        Ok(())
    })
}

#[test]
fn same_repository_has_independent_instances() -> Result<()> {
    isolated("same_repository_has_independent_instances", async {
        let dir = tempfile::tempdir()?;
        let cfg = config(&dir)?;
        let first = reopen(&cfg).await?;
        let mut second_cfg = cfg.clone();
        second_cfg.instance = "review".into();
        for binding in &mut second_cfg.bindings {
            if binding.target == "superagent:default" {
                binding.target = "superagent:review".into();
            }
        }
        let second = reopen(&second_cfg).await?;
        assert_ne!(first.host.main_session(), second.host.main_session());
        assert_ne!(first.host.main_workspace(), second.host.main_workspace());
        let a = first.io.queue.ingest(event("input", "1")).await?;
        let b = second.io.queue.ingest(event("input", "1")).await?;
        assert!(!a.duplicate && !b.duplicate);
        assert_ne!(a.id, b.id);
        first.io.queue.accept_one(&first.host).await?;
        assert_eq!(first.host.snapshot()?.pending_effects.len(), 1);
        assert!(second.host.snapshot()?.pending_effects.is_empty());
        assert!(second
            .io
            .queue
            .run(move |bridge| bridge.observe_reply(&claim(a.id)))
            .await
            .is_err());
        let mut invalid = cfg.clone();
        invalid.instance = "../default".into();
        assert!(reopen(&invalid).await.is_err());
        invalid.instance = "third".into();
        invalid
            .repositories
            .insert("extra".into(), dir.path().join("repo"));
        assert!(reopen(&invalid).await.is_err());
        drop(first);
        let other = tempfile::tempdir()?;
        invalid = cfg.clone();
        invalid.repositories = config(&other)?.repositories;
        assert!(
            reopen(&invalid).await.is_err(),
            "project IDs cannot redirect history to another checkout"
        );
        assert!(reopen(&cfg).await.is_ok());
        Ok(())
    })
}

#[test]
fn inbox_cannot_redirect_queued_work_to_a_new_project() -> Result<()> {
    isolated(
        "inbox_cannot_redirect_queued_work_to_a_new_project",
        async {
            let dir = tempfile::tempdir()?;
            let mut cfg = config(&dir)?;
            let first = reopen(&cfg).await?;
            let main = first.host.main_session().to_owned();
            let queued = first.io.queue.ingest(event("old", "1")).await?.id;
            let chat = first.io.queue.ingest(event("chat", "77")).await?.id;
            drop(first);
            let other = tempfile::tempdir()?;
            cfg.policy.version += 1;
            cfg.policy.project.as_mut().unwrap().id = "other".into();
            let repo = config(&other)?.repositories.remove("demo").unwrap();
            cfg.repositories = BTreeMap::from([("other".into(), repo)]);
            let next = reopen(&cfg).await?;
            assert_eq!(next.host.main_session(), main);
            let q = &next.io.queue;
            assert!(q.accept_one(&next.host).await?);
            assert!(!q.accept_one(&next.host).await?);
            assert!(next.host.snapshot()?.pending_effects.is_empty());
            q.run(move |b| {
                assert!(b.queue.delivery_status(&queued)?.revoked);
                assert_eq!(b.claim_ordinary()?.unwrap().0, chat);
                Ok(())
            })
            .await?;
            assert!(q.ingest(event("old", "1")).await?.duplicate);
            assert!(!q.accept_one(&next.host).await?);
            q.ingest(event("new", "2")).await?;
            assert!(q.accept_one(&next.host).await?);
            assert_eq!(next.host.snapshot()?.pending_effects.len(), 1);
            Ok(())
        },
    )
}

#[test]
fn owner_dispatch_survives_settings_change() -> Result<()> {
    isolated(
        "owner_dispatch_survives_settings_change",
        management::exercise_owner_dispatch(),
    )
}

#[test]
fn managed_operator() -> Result<()> {
    isolated("managed_operator", management::exercise())
}
#[test]
fn owner_handoff() -> Result<()> {
    isolated("owner_handoff", owner::exercise())
}

#[test]
fn managed_restart() -> Result<()> {
    isolated("managed_restart", async {
        use openbitfun_core::service::config::{
            get_global_config_service, initialize_global_config, types::AIModelConfig,
        };
        use openbitfun_services_core::process_manager::create_tokio_command;
        initialize_global_config().await?;
        openbitfun_core::infrastructure::ai::AIClientFactory::initialize_global().await?;
        use openbitfun_core::agentic::system::{init_agentic_system_for_profile, DeliveryProfile};
        use openbitfun_core::service::workspace::{set_global_workspace_service, WorkspaceService};
        set_global_workspace_service(Arc::new(WorkspaceService::new().await?));
        let _system = init_agentic_system_for_profile(DeliveryProfile::Server).await?;
        let config = get_global_config_service().await?;
        for id in ["fixture-main", "fixture-worker"] {
            config
                .install_runtime_ai_model(AIModelConfig {
                    id: id.into(),
                    name: id.into(),
                    provider: "openai".into(),
                    model_name: id.into(),
                    enabled: true,
                    base_url: "https://example.invalid/v1".into(),
                    api_key: "fixture".into(),
                    ..Default::default()
                })
                .await?;
        }
        async fn operator(request: Value) -> Result<Value> {
            control(serde_json::from_value(request)?)
                .await
                .map_err(anyhow::Error::msg)
        }
        let view = operator(json!({"action":"view"})).await?;
        assert_eq!(view["capabilities"]["owner_dispatch"], true);
        assert_eq!(view["capabilities"]["feishu_socket"], true);
        assert_eq!(view["settings"]["feishu"]["mode"], "socket");
        assert_eq!(view["dispatch_new_bindings"], true);
        let templates = view["templates"].as_array().unwrap();
        for channel in ["github", "feishu"] {
            let rule = templates
                .iter()
                .find(|rule| rule["connection"] == channel)
                .unwrap();
            assert_eq!(rule["target"], "superagent:default");
            assert_eq!(rule["require_addressed"], false);
            assert_eq!(rule["reply"], true);
        }
        if let Ok(expected) = std::env::var("OBF_OWNER_PROBE") {
            assert_eq!(view["live"]["session"], expected);
            let catalog = operator(json!({"action":"session_catalog"})).await?;
            assert_eq!(catalog["rows"][0]["proxy"], true);
            assert_eq!(catalog["rows"][0]["product"], true);
            let page = operator(json!({"action":"session_page","session":expected})).await?;
            assert_eq!(page["turns"], json!([]));
            operator(json!({"action":"pause","version":1,"paused":true})).await?;
            operator(json!({"action":"send","id":"persisted","text":"queued until resumed"}))
                .await?;
            return Ok(());
        }
        assert!(view["live"].is_null());
        let user = PathBuf::from(std::env::var_os("OPENBITFUN_USER_ROOT").unwrap());
        let old = user.join("data/superagents/default");
        std::fs::create_dir_all(&old)?;
        std::fs::write(old.join("binding.json"), "must not be read")?;
        let mut settings = view["settings"].clone();
        settings["model"] = json!("fixture-main");
        settings["worker_model"] = json!("fixture-worker");
        let enabled = operator(json!({"action":"save","settings":settings})).await?;
        assert!(enabled["error"].is_null(), "{enabled}");
        let id = enabled["live"]["session"]
            .as_str()
            .context("missing main session")?;
        let status = create_tokio_command(std::env::current_exe()?)
            .args(["--exact", "tests::managed_restart", "--nocapture"])
            .env("OBF_OWNER_PROBE", id)
            .status()
            .await?;
        ensure!(status.success(), "secondary host failed");
        shutdown().await;
        let restored = operator(json!({"action":"view"})).await?;
        assert_eq!(restored["live"]["session"], id);
        assert_eq!(
            restored["live"]["messages"][0]["text"],
            "queued until resumed"
        );
        assert_eq!(restored["settings"]["paused"], true);
        assert!(operator(json!({"action":"save","settings":settings}))
            .await
            .is_err());
        operator(json!({"action":"disable","version":2})).await?;
        shutdown().await;
        let home = PathBuf::from(std::env::var_os("OPENBITFUN_HOME").unwrap());
        let state = home.join("superagents/default");
        assert!(state.join("binding.json").is_file());
        assert!(state.join("sessions.json").is_file());
        assert_eq!(
            std::fs::read_to_string(old.join("binding.json"))?,
            "must not be read"
        );
        assert_eq!(std::fs::read_dir(old)?.count(), 1);
        Ok(())
    })
}

#[cfg(unix)]
#[test]
fn feishu_worker_uses_instance_github() -> Result<()> {
    isolated("feishu_worker_uses_instance_github", async {
        let dir = tempfile::tempdir()?;
        let mut cfg = config(&dir)?;
        cfg.repositories.clear();
        cfg.bindings.retain(|r| r.connection == "feishu");
        cfg.bindings[0].actors = vec!["alice".into()];
        cfg.policy.actors = vec!["feishu:alice".into()];
        cfg.policy.project = None;
        cfg.policy.targets = vec![engine::ProjectGrant {
            id: store::binding_target(&cfg.bindings[0])?,
            actors: cfg.policy.actors.clone(),
        }];
        let model = Arc::new(Script {
            write: true,
            ..Default::default()
        });
        let service = Service::open(&cfg, model.clone(), None, vec![]).await?;
        let platform = delivery::fixture_identity(dir.path(), false)?;
        assert!(platform.repositories().is_empty());
        service
            .io
            .github
            .set(platform.clone())
            .map_err(|_| anyhow!("fixture"))?;
        assert_eq!(service.io.github_account().as_deref(), Some("bot"));
        let host = &service.host;
        let q = &service.io.queue;
        q.ingest_channel(threadport::Event {
            connection: "feishu".into(),
            actor: "alice".into(),
            path: vec!["room".into(), "root".into()],
            text: "@helper make a PR in fixture/sample".into(),
            ..event("root", "1")
        })
        .await?;
        assert!(q.accept_one(host).await?);
        let stop = CancellationToken::new();
        let driver = host.clone();
        let token = stop.clone();
        let job = tokio::spawn(async move { driver.serve(token).await });
        until(|| {
            model.workers.load(Ordering::SeqCst) > 0
                || !host.snapshot().unwrap().failed_effects.is_empty()
        })
        .await;
        let run = host
            .snapshot()?
            .running
            .into_iter()
            .next()
            .context("worker was not dispatched")?;
        assert!(run.assignment.project.starts_with("feishu:"));
        let (_, path) = host.verified_workspace(&run.assignment).await?;
        let shell = service
            .io
            .worker_shell(host, &run.assignment, &path)
            .await?
            .unwrap();
        let binding = shell.github.as_ref().unwrap();
        assert_eq!(binding.account, "bot");
        assert!(binding.repository.is_none());
        let env = &shell.environment;
        assert!(!env.variables.contains_key("SUPERAGENT_REPOSITORY"));
        assert_eq!(env.variables["GIT_AUTHOR_NAME"], "bot");
        // Only file:// transport is enabled by the fixture. gh is a local stub.
        let mut command = create_command("sh");
        for name in &env.remove {
            command.env_remove(name);
        }
        let output = command
            .current_dir(&path)
            .envs(&env.variables)
            .args([
                "-ec",
                r#"
            git clone https://github.com/fixture/sample.git repo
            cd repo
            git switch -c feature/from-chat
            echo work > file
            git add file
            git commit -m 'local test'
            git push -u origin HEAD
            gh pr create --draft
        "#,
            ])
            .output()?;
        ensure!(
            output.status.success(),
            "fixture: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(service
            .io
            .link_worker_pr(host, &run, binding, 9, Some("other/repo"))
            .await
            .is_err());
        assert!(service
            .io
            .link_worker_pr(host, &run, binding, 8, None)
            .await
            .is_err());
        let url = service
            .io
            .link_worker_pr(host, &run, binding, 9, Some("fixture/sample"))
            .await?;
        assert_eq!(url, "https://github.com/fixture/sample/pull/9");
        let resumed = service
            .io
            .worker_shell(host, &run.assignment, &path)
            .await?
            .unwrap();
        let github = resumed.github.unwrap();
        assert_eq!(github.repository.as_deref(), Some("fixture/sample"));
        assert_eq!(github.branch, "feature/from-chat");
        assert_eq!(
            resumed.environment.variables["SUPERAGENT_BRANCH"],
            github.branch
        );
        assert_eq!(
            resumed.environment.variables["SUPERAGENT_REPOSITORY"],
            "fixture/sample"
        );
        stop.cancel();
        model.resume.notify_one();
        job.await??;
        Ok(())
    })
}

#[test]
fn github_credentials() -> Result<()> {
    isolated("github_credentials", crate::github::exercise_credentials())
}

#[test]
fn issue_context_survives_dispatch() -> Result<()> {
    isolated("issue_context_survives_dispatch", async {
        #[derive(Default)]
        struct Source(AtomicUsize);
        #[async_trait]
        impl store::SourceReader for Source {
            fn connection(&self) -> &str {
                "github"
            }
            async fn read(
                &self,
                e: &threadport::Event,
                page: Option<u32>,
            ) -> Result<threadport::ThreadPage> {
                ensure!(e.path == ["42", "8"] && e.reply_to.is_none());
                self.0.fetch_add(1, Ordering::SeqCst);
                let body = if page.is_some() {
                    "fresh page"
                } else {
                    "add an AGENTS.MD"
                };
                Ok(threadport::ThreadPage {
                    resource: "fixture/repo#8".into(),
                    kind: "issue".into(),
                    title: "add an AGENTS.MD".into(),
                    url: "https://github.com/fixture/repo/issues/8".into(),
                    state: "open".into(),
                    topic: threadport::ThreadMessage {
                        id: "8".into(),
                        author: "alice".into(),
                        text: body.into(),
                        truncated: false,
                        location: None,
                    },
                    messages: vec![],
                    page: 1,
                    previous: None,
                    next: None,
                    warning: None,
                })
            }
        }
        let dir = tempfile::tempdir()?;
        let mut cfg = config(&dir)?;
        cfg.bindings[0].require_addressed = true;
        let model = Arc::new(Script {
            issue: true,
            ..Default::default()
        });
        model.resume.notify_one();
        let service =
            Service::open_models(&cfg, model.clone(), model.clone(), None, vec![], true, None)
                .await?;
        let io = service.io.clone();
        let host = service.host.clone();
        let reader = Arc::new(Source::default());

        let mut issue = event("42:issue:8", "8");
        issue.addressed = false;
        issue.text = "add an AGENTS.MD".into();
        io.queue.ingest(issue).await?;
        let mut mention = event("42:comment:99", "8");
        mention.text = "@helper ".into();
        io.queue.ingest(mention.clone()).await?;
        io.queue.ingest(mention).await?;
        let captured = Arc::new(Capture::default());
        let stop = CancellationToken::new();
        let mut adapters = hooks(captured.clone())?;
        adapters.readers.push(reader.clone());
        let job = tokio::spawn(service.serve(adapters, None, stop.clone()));
        for expected in ["ListFiles", "SearchFiles", "Write", "RunTests"] {
            let permit = tokio::time::timeout(Duration::from_secs(6), async {
                loop {
                    if let Some((_, (details, tx))) = io.pending.lock().await.drain().next() {
                        break (details, tx);
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await?;
            assert_eq!(permit.0["action"], expected);
            if expected == "Write" {
                assert_eq!(permit.0["details"]["arguments"]["file_path"], "AGENTS.MD");
            }
            if expected == "RunTests" {
                assert_eq!(permit.0["details"]["arguments"]["command"], "node --test");
            }
            permit.1.send(expected != "RunTests").unwrap();
        }
        until(|| !captured.replies().is_empty()).await;
        let state = host.snapshot()?;
        assert_eq!(state.tickets.len(), 1);
        let (_, tree) = host
            .verified_workspace(&state.tickets[0].assignment)
            .await?;
        assert_eq!(
            std::fs::read_to_string(tree.join("AGENTS.MD"))?,
            "# Project instructions"
        );
        assert!(!cfg.repositories["demo"].join("AGENTS.MD").exists());
        assert_eq!(
            reader.0.load(Ordering::SeqCst),
            2,
            "one snapshot and one explicit page"
        );
        stop.cancel();
        job.await??;
        Ok(())
    })
}

fn product_response(previous: &[Value], body: &Value, owner_ticket: Option<(u64, u64)>) -> String {
    let has_tools = |v: &Value| v["tools"].as_array().is_some_and(|tools| !tools.is_empty());
    let worker = body["model"] == "fixture-worker";
    let round = previous
        .iter()
        .filter(|v| v["model"] == body["model"] && has_tools(v))
        .count();
    let call = if has_tools(body) {
        match (worker, round) {
            // Complete cards permit immediate routing, work and review.
            (false, 0) => Some((
                "OrchestratorDecide",
                json!({"action":"dispatch","acknowledgement":"On it","goal":{
                    "workspace_name":"../Add Tetris Game","objective":"inspect sample, add a file and open a draft PR"
                }}),
            )),
            (true, 0) => Some((
                "ExecCommand",
                json!({"cmd":r#"test ! -e .git && git clone "https://github.com/$SUPERAGENT_REPOSITORY.git" repo"#}),
            )),
            (true, 1) => Some(("Write", json!({"payload":"+++ repo/new.txt\ntest"}))),
            (true, 2) => Some((
                "ExecCommand",
                json!({"cmd":r#"cd repo && cat sample.txt && git switch -c "$SUPERAGENT_BRANCH" && git add new.txt && git commit -m "fixture" && git push -u origin HEAD && gh pr create --draft --title fixture --body checked"#}),
            )),
            (true, 3) => Some((
                "AssignmentReport",
                json!({"kind":"progress","summary":"published","pr_number":9}),
            )),
            (true, 4) => Some((
                "AssignmentReport",
                json!({"kind":"ready","summary":"checked","pr_number":9,"clear_question":true}),
            )),
            // Same worker, direct chat. A coding request can update the
            // original PR branch, but cannot forge a second ticket report.
            (true, 6) => Some((
                "Write",
                json!({"payload":"+++ repo/followup.txt\nfrom chat"}),
            )),
            (true, 7) => Some((
                "ExecCommand",
                json!({"cmd":r#"cd repo && test "$(git branch --show-current)" = "$SUPERAGENT_BRANCH" && test "$SUPERAGENT_REPOSITORY" = fixture/sample && git add followup.txt && git commit -m "Follow up" && git push origin HEAD && echo direct-push-complete"#}),
            )),
            (true, 8) => Some((
                "AssignmentReport",
                json!({"kind":"failed","summary":"unauthorized"}),
            )),
            // A subsequent report-only engine turn must reject writes even
            // though the same tool schema is still in the prompt.
            (true, 10) => Some(("AssignmentContext", json!({}))),
            (true, 11) => Some(("Write", json!({"payload":"+++ forbidden.txt\nno"}))),
            (true, 12) => Some((
                "AssignmentReport",
                json!({"kind":"ready","summary":"status checked"}),
            )),
            (false, 2) => Some((
                "OrchestratorReply",
                json!({"text":"checked","purpose":"result"}),
            )),
            (false, 4) => Some(("OrchestratorContext", json!({}))),
            (false, 5) => Some((
                "OrchestratorRead",
                json!({"resource":"transcript","ticket":owner_ticket.unwrap_or_default().0,"limit":30}),
            )),
            (false, 6) => Some((
                "OrchestratorManage",
                json!({"action":"request_status","ticket":owner_ticket.unwrap_or_default().0,"revision":owner_ticket.unwrap_or_default().1}),
            )),
            (false, 7) => Some((
                "OrchestratorDecide",
                json!({"action":"answer","text":"already ready"}),
            )),
            _ => None,
        }
    } else {
        None
    };
    let seq = previous.len();
    let (delta, end) = match call {
        Some((name, args)) => (
            json!({"role":"assistant","tool_calls":[{
                "index":0,"id":format!("call-{seq}"),"type":"function",
                "function":{"name":name,"arguments":args.to_string()}
            }]}),
            "tool_calls",
        ),
        None => (json!({"role":"assistant","content":"Done."}), "stop"),
    };
    let chunk = |delta: Value, end: Value| {
        json!({
            "id":format!("resp-{seq}"),"model":body["model"],"object":"chat.completion.chunk",
            "created":1,"choices":[{"index":0,"delta":delta,"finish_reason":end}]
        })
    };
    format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        chunk(delta, Value::Null),
        chunk(json!({}), json!(end))
    )
}

/// Requires the SDK tool groups (git, browser-web, MCP, computer-use, image
/// analysis/generation and office-documents). No external service or API key.
#[test]
#[ignore = "requires the product coding tool packs"]
fn product_conversation() -> Result<()> {
    isolated("product_conversation", async {
        use openbitfun_core::{
            agentic::system::{init_agentic_system_for_profile, DeliveryProfile},
            infrastructure::ai::AIClientFactory,
            service::{
                config::{
                    get_global_config_service, initialize_global_config, types::AIModelConfig,
                },
                workspace::{set_global_workspace_service, WorkspaceService},
            },
        };
        let dir = tempfile::tempdir()?;
        let mut cfg = config(&dir)?;
        cfg.policy.actors.push("device:owner".into());
        cfg.policy
            .project
            .as_mut()
            .unwrap()
            .actors
            .push("device:owner".into());
        let mut local = binding("local", "device", &["owner"], "superagent:default");
        local.actors = vec!["owner".into()];
        cfg.bindings.push(local);
        let source = cfg.repositories.remove("demo").unwrap();
        cfg.policy.targets.push(engine::ProjectGrant {
            id: store::binding_target(&cfg.bindings[0])?,
            ..cfg.policy.project.clone().unwrap()
        });
        cfg.policy.project.as_mut().unwrap().id = "tasks".into();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}/v1", listener.local_addr()?);
        let trace = Arc::new(Mutex::new(Vec::new()));
        let captured = trace.clone();
        let owner_ticket = Arc::new(std::sync::OnceLock::new());
        let selected = owner_ticket.clone();
        let app = axum::Router::new().fallback(move |axum::Json(body): axum::Json<Value>| {
            let captured = captured.clone();
            let ticket = selected.get().copied();
            async move {
                let mut requests = captured.lock().unwrap();
                let stream = product_response(&requests, &body, ticket);
                requests.push(body);
                ([("content-type", "text/event-stream")], stream)
            }
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        initialize_global_config().await?;
        AIClientFactory::initialize_global().await?;
        set_global_workspace_service(Arc::new(WorkspaceService::new().await?));
        let system = init_agentic_system_for_profile(DeliveryProfile::Sdk).await?;
        system.coordinator.set_terminal_port(
            openbitfun_core::product_runtime::CoreRuntimeServicesProvider::terminal_port(),
        );
        let config = get_global_config_service().await?;
        for id in ["fixture-main", "fixture-worker"] {
            config
                .install_runtime_ai_model(AIModelConfig {
                    id: id.into(),
                    name: id.into(),
                    provider: "openai".into(),
                    model_name: id.into(),
                    enabled: true,
                    base_url: endpoint.clone(),
                    api_key: "fixture".into(),
                    ..Default::default()
                })
                .await?;
        }
        let factory = AIClientFactory::get_global().await?;
        let service = Service::open_models(
            &cfg,
            factory.get_client_resolved("fixture-main").await?,
            factory.get_client_resolved("fixture-worker").await?,
            None,
            vec![],
            true,
            Some(("fixture-main".into(), "fixture-worker".into())),
        )
        .await?;
        let host = service.host.clone();
        service
            .io
            .github
            .set(delivery::fixture_platform(dir.path())?)
            .map_err(|_| anyhow!("already installed"))?;
        ensure!(create_command("git")
            .current_dir(&source)
            .arg("push")
            .arg(dir.path().join("bare"))
            .args(["HEAD:refs/heads/main"])
            .status()?
            .success());
        ensure!(create_command("git")
            .current_dir(dir.path().join("bare"))
            .args(["symbolic-ref", "HEAD", "refs/heads/main"])
            .status()?
            .success());
        let manager = system.coordinator.get_session_manager();
        let main = manager.get_session(host.main_session()).unwrap();
        assert_eq!(main.agent_type, "SuperAgentMain");
        use openbitfun_core::runtime_ports::PermissionMode;
        assert_eq!(
            main.config.permission_mode,
            Some(PermissionMode::FullAccess)
        );
        // Simulate a pre-existing session created with the old default.
        manager
            .update_session_permission_mode(host.main_session(), Some(PermissionMode::Ask))
            .await?;
        let queue = &service.io.queue;
        queue.ingest(event("issue", "8")).await?;
        assert!(queue.accept_one(&host).await?);
        let stop = CancellationToken::new();
        let token = stop.clone();
        let driver = host.clone();
        let task = tokio::spawn(async move { driver.serve(token).await });
        // No client or permission responder is attached during this run.
        let done = tokio::time::timeout(
            Duration::from_secs(25),
            until(|| {
                task.is_finished()
                    || host.snapshot().is_ok_and(|s| {
                        s.tickets.iter().any(|t| t.phase == Phase::Ready)
                            && s.running.is_empty()
                            && !host.session_running(host.main_session())
                    })
            }),
        )
        .await;
        if task.is_finished() {
            task.await??;
            anyhow::bail!("driver exited")
        }
        if done.is_err() {
            eprintln!(
                "state {:?} requests {}",
                host.snapshot()?,
                trace.lock().unwrap().len()
            );
            for req in trace.lock().unwrap().iter() {
                eprintln!(
                    "model {} last {:?}",
                    req["model"],
                    req["messages"].as_array().and_then(|m| m.last()).map(|m| m
                        .to_string()
                        .chars()
                        .take(420)
                        .collect::<String>())
                );
            }
            anyhow::bail!("worker failed to settle");
        }
        // Confirm both replies reached the durable outbox before asking the owner question.
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                while queue.run(store::Bridge::flush).await? {}
                let count = queue
                    .run(|b| {
                        const SQL: &str = "SELECT COUNT(DISTINCT body) FROM reports
                        WHERE body IN ('On it','checked') AND outbox IS NOT NULL";
                        Ok(b.journal.query_row(SQL, [], |r| r.get::<_, u64>(0))?)
                    })
                    .await?;
                if count == 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("missing acknowledgement or final reply")??;
        let t = host.snapshot()?.tickets.remove(0);
        owner_ticket.set((t.assignment.ticket, t.revision)).unwrap();
        queue
            .ingest(threadport::Event {
                connection: "device".into(),
                id: "inspect".into(),
                path: vec!["owner".into(), "question".into()],
                actor: "owner".into(),
                addressed: true,
                from_self: false,
                text: "Check the worker transcript and request any missing report".into(),
                reply_to: Some("inspect".into()),
            })
            .await?;
        assert!(queue.accept_one(&host).await?);
        tokio::time::timeout(
            Duration::from_secs(15),
            until(|| {
                trace
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|v| {
                        v["model"] == "fixture-main"
                            && v["tools"].as_array().is_some_and(|a| !a.is_empty())
                    })
                    .count()
                    >= 9
                    && !host.session_running(host.main_session())
            }),
        )
        .await?;
        stop.cancel();
        task.await??;
        assert_eq!(
            manager.session_permission_mode(host.main_session()),
            Some(PermissionMode::FullAccess)
        );
        let (res, path) = host
            .verified_workspace(&host.snapshot()?.tickets[0].assignment)
            .await?;
        assert!(res.baseline.is_none() && !path.join(".git").exists());
        assert!(path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("add-tetris-game-"));
        let checkout = path.join("repo");
        assert_eq!(
            host.workspace_repositories(&t.assignment).await?,
            [checkout.clone()]
        );
        let worker = manager.get_session(&res.session).unwrap();
        let author = openbitfun_core::service::git::execute_git_readonly_command(
            checkout.to_str().unwrap(),
            &["log", "-1", "--format=%an <%ae>"],
        )
        .await?;
        assert_eq!(author.trim(), "bot <999+bot@users.noreply.github.com>");
        assert_eq!(worker.agent_type, "SuperAgentWorker");
        assert_eq!(
            worker.config.permission_mode,
            Some(PermissionMode::FullAccess)
        );
        let ticket = host.snapshot()?.tickets[0].assignment.ticket;
        assert_eq!(
            delivery::preview(&host, queue, ticket).await?["can_publish"],
            false
        );
        assert_eq!(worker.config.workspace_path.as_deref(), path.to_str());
        assert_eq!(worker.dialog_turn_ids.len(), 1);
        let mut row = transcript::Row::new("default", res.session.clone(), path.clone())?;
        row.product = true;
        assert_eq!(Some(&row.workspace_id), worker.config.workspace_id.as_ref());
        let snapshots = openbitfun_core::service::snapshot::open_snapshot_history_for_workspace(
            &row.workspace_id,
        )
        .await?;
        let modified = snapshots.get_all_modified_files().await?;
        assert!(
            modified.iter().any(|p| p.ends_with("repo/new.txt")),
            "missing worker snapshot: {modified:?}"
        );
        let page = transcript::product_page(&row, None, None).await?;
        assert_eq!(page["turns"][0]["status"], "done");
        assert!(page["turns"][0]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["tool"]["name"] == "ExecCommand"));
        assert!(
            transcript::product_page(&row, None, page["cursor"].as_str())
                .await?
                .is_null()
        );
        // Same task directory and mock remote, but no delivery record (process loss
        // after gh pr create). The watcher must find the existing PR without
        // pushing or creating another one.
        let lost = tempfile::tempdir()?;
        let empty = Queue::open(lost.path(), "default")?;
        let platform = service.io.github.get().unwrap().as_ref();
        let repo = platform.repositories()[0].clone();
        let t = host.snapshot()?.tickets.remove(0);
        let branch = worker_shell::branch(&host, &t.assignment);
        assert_eq!(
            activity::recover(platform, &empty, &host, &repo, &t, &branch).await?,
            Some(9)
        );
        let recovered = empty
            .run(|b| {
                Ok(b.journal.query_row(
                    "SELECT ticket FROM deliveries WHERE number=9 AND digest LIKE 'recovered/%'",
                    [],
                    |r| r.get::<_, u64>(0),
                )?)
            })
            .await?;
        assert_eq!(recovered, ticket);
        // The same sessions can answer direct questions after the assignment
        // has settled. Inspect what actually reached the model via the scheduler.
        let before_chat = trace.lock().unwrap().len();
        let revision = host.snapshot()?.revision;
        for (session, question) in [
            (host.main_session(), "Which tasks are ready?"),
            (
                res.session.as_str(),
                "Add followup.txt and push to the same PR",
            ),
        ] {
            host.chat(session, uuid::Uuid::new_v4().to_string(), question.into())
                .await?;
            tokio::time::timeout(
                Duration::from_secs(10),
                until(|| !host.session_running(session)),
            )
            .await?;
        }
        assert_eq!(host.snapshot()?.revision, revision);
        assert!(checkout.join("followup.txt").exists());
        let git = openbitfun_core::service::git::execute_git_readonly_command;
        assert_eq!(
            git(
                checkout.to_str().unwrap(),
                &["log", "-1", "--format=%an <%ae>"]
            )
            .await?
            .trim(),
            "bot <999+bot@users.noreply.github.com>"
        );
        assert_eq!(
            git(checkout.to_str().unwrap(), &["rev-parse", "HEAD"]).await?,
            git(checkout.to_str().unwrap(), &["rev-parse", "@{upstream}"]).await?
        );
        let after_chat = trace.lock().unwrap().len();
        host.submit(
            "report-only",
            engine::Command::Signal {
                assignment: t.assignment.clone(),
                text: "Report status without edits".into(),
                report_only: true,
            },
        )?;
        let stop = CancellationToken::new();
        let token = stop.clone();
        let driver = host.clone();
        let job = tokio::spawn(async move { driver.serve(token).await });
        tokio::time::timeout(
            Duration::from_secs(12),
            until(|| {
                host.snapshot().is_ok_and(|s| {
                    s.tickets.iter().any(|t| {
                        t.phase == Phase::Ready
                            && t.report
                                .as_ref()
                                .is_some_and(|r| r.summary == "status checked")
                    })
                })
            }),
        )
        .await?;
        stop.cancel();
        job.await??;
        assert!(!path.join("forbidden.txt").exists());
        // Undo a tracked nested edit without removing the clone or affecting
        // the source repository. Shell side effects are outside file undo.
        let history = openbitfun_core::service::snapshot::open_snapshot_history_for_workspace(
            &row.workspace_id,
        )
        .await?;
        let restored = history
            .rollback_workspace_files_to_boundary(&res.session, 0)
            .await?;
        assert!(
            restored.iter().any(|p| p.ends_with("repo/new.txt")),
            "{restored:?}"
        );
        assert!(!checkout.join("new.txt").exists());
        assert!(checkout.join(".git").is_dir() && checkout.join("sample.txt").is_file());
        assert!(!source.join("new.txt").exists());
        let mut wrong = repo.clone();
        wrong.id += 1;
        assert!(delivery::checkout(&host, &t.assignment, &wrong, &branch)
            .await
            .is_err());
        ensure!(create_command("git")
            .current_dir(&checkout)
            .args([
                "remote",
                "set-url",
                "origin",
                "https://github.com/fixture/other.git"
            ])
            .status()?
            .success());
        assert!(delivery::checkout(&host, &t.assignment, &repo, &branch)
            .await?
            .is_none());
        server.abort();
        let requests = trace.lock().unwrap();
        let owner_results = requests
            .iter()
            .filter(|r| r["model"] == "fixture-main")
            .flat_map(|r| r["messages"].as_array().unwrap())
            .filter(|m| m["role"] == "tool")
            .map(|m| m["content"].to_string())
            .collect::<Vec<_>>();
        assert!(
            owner_results
                .iter()
                .any(|s| s.contains("turnIndex") && s.contains("ExecCommand")),
            "no worker transcript"
        );
        assert!(
            owner_results.iter().any(|s| s.contains("Ignored")),
            "status must not wake a ready worker"
        );
        let first = |model: &str| {
            requests
                .iter()
                .find(|v| {
                    v["model"] == model && v["tools"].as_array().is_some_and(|t| !t.is_empty())
                })
                .unwrap()
        };
        let names = |req: &Value| {
            req["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["function"]["name"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        let main_tools = names(first("fixture-main"));
        let worker_tools = names(first("fixture-worker"));
        // Compare the complete ordered wire schemas, including descriptions,
        // and the system prompt, not just the set of tool names.
        for model in ["fixture-main", "fixture-worker"] {
            let baseline = first(model);
            let mut seen = false;
            for request in requests[before_chat..].iter().filter(|r| {
                r["model"] == model && r["tools"].as_array().is_some_and(|a| !a.is_empty())
            }) {
                seen = true;
                assert_eq!(
                    request["tools"], baseline["tools"],
                    "catalog changed for {model}"
                );
                assert_eq!(request["messages"][0]["role"], "system");
                assert_eq!(
                    request["messages"][0], baseline["messages"][0],
                    "system prompt changed for {model}"
                );
            }
            assert!(seen);
        }
        assert!(main_tools.iter().any(|n| n == "OrchestratorRequest"));
        assert!(main_tools.iter().any(|n| n == "OrchestratorDecide"));
        let contains_result = |requests: &[Value], needle: &str| {
            requests
                .iter()
                .filter(|r| r["model"] == "fixture-worker")
                .filter_map(|r| r["messages"].as_array()?.last())
                .any(|m| m["role"] == "tool" && m["content"].to_string().contains(needle))
        };
        assert!(contains_result(
            &requests[before_chat..after_chat],
            "direct-push-complete"
        ));
        assert!(contains_result(
            &requests[before_chat..after_chat],
            "unavailable in direct conversation"
        ));
        assert!(contains_result(
            &requests[after_chat..],
            "unavailable in the current engine turn"
        ));
        assert!(!main_tools.contains(&"ExecCommand".into()));
        for name in ["OrchestratorRead", "OrchestratorManage"] {
            assert!(main_tools.contains(&name.into()));
            assert!(!worker_tools.contains(&name.into()));
        }
        for (model, fields) in [
            ("fixture-main", ["Evaluate", "github_account", "can_manage"]),
            (
                "fixture-worker",
                ["mandate", "pending_question", "fixture/sample"],
            ),
        ] {
            let messages = first(model)["messages"].as_array().unwrap();
            let system = messages[0]["content"].to_string();
            assert!(system.contains("Language Preference"));
            assert!(!system.contains("{LANGUAGE_PREFERENCE}"));
            assert!(!system.contains("@helper test"));
            let turn = messages.last().unwrap();
            assert_eq!(turn["role"], "user");
            let text = turn["content"].to_string();
            for field in fields
                .into_iter()
                .chain(["Automatic task card", "@helper test"])
            {
                assert!(text.contains(field), "missing {field} for {model}: {text}");
            }
        }
        // Review and follow-up turns also carry the current facts. Look only at
        // the new user message so an older tool result cannot satisfy the test.
        for (model, fields) in [
            (
                "fixture-main",
                [
                    "Review",
                    "human_action",
                    "https://github.com/fixture/sample/pull/9",
                ],
            ),
            (
                "fixture-worker",
                [
                    "report_only",
                    "Report status without edits",
                    "pending_question",
                ],
            ),
        ] {
            assert!(
                requests
                    .iter()
                    .filter(|r| r["model"] == model)
                    .filter_map(|r| r["messages"].as_array()?.last())
                    .filter(|m| m["role"] == "user")
                    .any(|m| {
                        let text = m["content"].to_string();
                        fields.iter().all(|field| text.contains(field))
                    }),
                "missing automatic follow-up for {model}"
            );
        }
        let schema = first("fixture-main")["tools"].to_string();
        assert!(schema.contains("workspace_name") && schema.contains("objective"));
        assert!(schema.contains("acknowledgement") && schema.contains("purpose"));
        assert!(first("fixture-worker")["tools"]
            .to_string()
            .contains("question_for_delivery"));
        assert!(worker_tools.contains(&"AssignmentAck".into()));
        assert!(!worker_tools.contains(&"OrchestratorDecide".into()));
        assert!(!worker_tools.contains(&"AssignmentDraftPR".into()));
        assert!(first("fixture-worker")["tools"]
            .to_string()
            .contains("pr_number"));
        for tool in [
            "AssignmentContext",
            "AssignmentReport",
            "ExecCommand",
            "Read",
            "Edit",
            "Grep",
            "Glob",
        ] {
            assert!(
                worker_tools.contains(&tool.to_owned()),
                "{tool} missing in {worker_tools:?}"
            );
        }
        let results = requests
            .iter()
            .filter(|r| r["model"] == "fixture-worker")
            .flat_map(|r| r["messages"].as_array().unwrap())
            .filter(|m| m["role"] == "tool")
            .map(|m| m["content"].to_string())
            .collect::<Vec<_>>();
        assert!(
            results.iter().any(|s| s.contains("abc")),
            "expected shell output: {results:?}"
        );
        assert!(!worker_tools.iter().any(|s| s == "SourceRead"));
        assert!(
            !results
                .iter()
                .any(|s| s.contains("Snapshot tracking could not start")),
            "snapshot warning: {results:?}"
        );
        assert!(
            results.iter().any(|s| s.contains("verified_pr")),
            "missing verified receipt: {results:?}"
        );
        assert!(
            results
                .iter()
                .any(|s| s.contains("https://github.com/fixture/sample/pull/9")),
            "expected unattended draft: {results:?}"
        );
        assert!(requests.iter().any(|r| r["model"] == "fixture-main"
            && r["messages"].to_string().contains("OrchestratorContext")));
        Ok(())
    })
}
