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
        repositories: BTreeMap::from([("demo".into(), repo)]),
        instance: "default".into(),
        model: "primary".into(),
        state_root: Some(dir.path().join("state")),
        port: 0,
        policy: Policy {
            project: Some(engine::ProjectGrant {
                id: "demo".into(),
                actors: vec!["github:8".into(), "feishu:8".into()],
                allow_write: false,
            }),
            version: 1,
            workers: 1,
            actors: vec!["github:8".into(), "feishu:8".into()],
            allow_write: false,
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
            None => ("ProjectContext", json!({})),
            Some("ProjectContext") if content.contains("Review") => {
                ("ProjectReply", json!({"text":"completed"}))
            }
            Some("ProjectContext") if self.issue => {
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
                    "ProjectDecide",
                    json!({"action":"dispatch","goal":{"objective":"add an AGENTS.MD","acceptance":["file exists"],"scope":"write"}}),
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
            Some("ProjectContext") if content.contains("feishu:8") => (
                "ProjectDecide",
                json!({"action":"answer","text":"chat answer"}),
            ),
            Some("ProjectContext") if self.write => (
                "ProjectDecide",
                json!({"action":"dispatch","goal":{"objective":"add file","acceptance":["added"],"scope":"write"}}),
            ),
            Some("ProjectContext") => (
                "ProjectDecide",
                json!({"action":"dispatch","goal":{"objective":"inspect sample","acceptance":["inspect"],"scope":"read"}}),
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
    feishu(&url, chat, true).await?.error_for_status()?;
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
        .env("OBF_CHANNEL_CHILD", name)
        .status()?;
    ensure!(status.success(), "channel integration test failed");
    Ok(())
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
                .join("../../../apps/project-agent/example.json");
            let mut definition = serde_json::from_slice::<Value>(&std::fs::read(example)?)?;
            definition["repositories"] = json!(cfg.repositories);
            definition["state_root"] = json!(cfg.state_root);
            definition["policy"] = json!(cfg.policy);
            definition["bindings"] = json!(cfg.bindings);
            let path = dir.path().join("inbox.json");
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
        assert!(workspace.ends_with("superagents/default/workspace"));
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
        if let Ok(expected) = std::env::var("OBF_OWNER_PROBE") {
            assert_eq!(view["live"]["session"], expected);
            operator(json!({"action":"pause","version":1,"paused":true})).await?;
            operator(json!({"action":"send","id":"persisted","text":"queued until resumed"}))
                .await?;
            return Ok(());
        }
        assert!(view["live"].is_null());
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
        cfg.policy.allow_write = true;
        cfg.policy.project.as_mut().unwrap().allow_write = true;
        cfg.bindings[0].require_addressed = true;
        let model = Arc::new(Script {
            issue: true,
            ..Default::default()
        });
        model.resume.notify_one();
        let service =
            Service::open_models(&cfg, model.clone(), model.clone(), None, vec![], true).await?;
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
        let (_, tree) = host.verified_worktree(&state.tickets[0].assignment).await?;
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
