use super::*;
use crate::infrastructure::ai::AIClient;
use engine::{Incoming, Phase};
use openbitfun_agent::{ModelMessage, ModelStream, ToolDefinition, UnifiedResponse};
use openbitfun_services_core::process_manager::create_command;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use tempfile::TempDir;

struct Io {
    posts: Mutex<Vec<(String, String)>>,
    requests: Mutex<Vec<(String, String)>>,
    approved: AtomicUsize,
}
impl Io {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            posts: Mutex::default(),
            requests: Mutex::default(),
            approved: AtomicUsize::new(0),
        })
    }
}
#[async_trait::async_trait]
impl InstanceIo for Io {
    async fn worker_shell(
        &self,
        _: &InstanceHost,
        _: &engine::Assignment,
        _: &Path,
    ) -> Result<Option<WorkerShell>> {
        Ok(Some(WorkerShell {
            environment: LocalCommandEnvironment::default(),
            github: None,
        }))
    }
    async fn request_evaluation(&self, _: &InstanceHost, turn: &str, text: String) -> Result<()> {
        self.requests.lock().unwrap().push((turn.to_owned(), text));
        Ok(())
    }
    async fn approve_file(&self, _run: &Run, req: &PermissionRequest) -> bool {
        self.approved.fetch_add(1, Ordering::SeqCst);
        match req.action.as_str() {
            "read" => req.resources == ["sample.txt"],
            "Write" => req.display_metadata["arguments"]["file_path"] == "sample.txt",
            _ => false,
        }
    }
    async fn reply(&self, c: &Claim) -> Outcome {
        let Effect::SendReply { delivery, text, .. } = &c.effect else {
            panic!()
        };
        assert_eq!(c.mode, Mode::Execute);
        self.posts
            .lock()
            .unwrap()
            .push((delivery.clone(), text.clone()));
        Outcome::Sent {
            receipt: format!("post-{}", c.lease.effect),
        }
    }
}

#[derive(Default)]
struct Script {
    inspect: bool,
    calls: AtomicUsize,
    worker_started: Notify,
    resume: Notify,
}
#[async_trait::async_trait]
impl ModelProvider for Script {
    fn model_id(&self) -> &str {
        "controlled"
    }
    async fn stream(
        &self,
        messages: Vec<ModelMessage>,
        tools: Vec<ToolDefinition>,
    ) -> Result<ModelStream> {
        let names = tools.iter().map(|t| t.name.as_str()).collect::<Vec<_>>();
        let worker = names.contains(&"AssignmentReport");
        if worker {
            assert_eq!(names.len(), 8);
            assert!(names.contains(&"ListFiles") && names.contains(&"SearchFiles"));
            assert!(names.contains(&"RunTests"));
            assert!(
                !names.contains(&"OrchestratorDecide")
                    && names.contains(&"Write")
                    && names.contains(&"Read")
            );
        } else {
            assert_eq!(names.len(), 4);
            assert!(names.contains(&"OrchestratorDecide") && !names.contains(&"Read"));
        }
        let last = messages.last().unwrap();
        let content = last.content.as_deref().unwrap_or_default();
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let (name, args) = match last.name.as_deref() {
            None if worker => {
                self.worker_started.notify_one();
                self.resume.notified().await;
                ("AssignmentContext", json!({}))
            }
            None if n == 0 => ("Read", json!({"file_path":"sample.txt"})),
            None => ("OrchestratorContext", json!({})),
            Some("Read") if !worker => {
                assert_eq!(last.is_error, Some(true));
                ("OrchestratorContext", json!({}))
            }
            Some("OrchestratorContext") if content.contains("Review") => {
                ("OrchestratorReply", json!({"text":"verified"}))
            }
            Some("OrchestratorContext") if self.inspect => (
                "OrchestratorDecide",
                json!({"action":"dispatch","goal":{"objective":"inspect sample"}}),
            ),
            Some("OrchestratorContext") => (
                "OrchestratorDecide",
                json!({"action":"dispatch","goal":{"objective":"update sample"}}),
            ),
            Some("AssignmentContext") if self.inspect => (
                "OrchestratorDecide",
                json!({"action":"answer","text":"forged"}),
            ),
            Some("OrchestratorDecide") if worker => {
                assert_eq!(last.is_error, Some(true));
                (
                    "AssignmentReport",
                    json!({"kind":"blocked","summary":"awaiting instructions"}),
                )
            }
            Some("AssignmentContext") => ("Read", json!({"file_path":"sample.txt"})),
            Some("Read") => {
                assert!(
                    content.contains("original") || content.contains("edited"),
                    "{content}"
                );
                (
                    "Write",
                    json!({"file_path":"sample.txt","content":"edited"}),
                )
            }
            Some("Write") => {
                assert_ne!(last.is_error, Some(true), "{content}");
                (
                    "AssignmentReport",
                    json!({"kind":"ready","summary":"sample changed","evidence":["sample.txt"]}),
                )
            }
            Some("AssignmentReport" | "OrchestratorDecide" | "OrchestratorReply") => {
                assert_ne!(last.is_error, Some(true), "{content}");
                return Ok(ModelStream::new(futures::stream::iter([Ok(
                    UnifiedResponse {
                        text: Some("done".into()),
                        finish_reason: Some("stop".into()),
                        ..Default::default()
                    },
                )])));
            }
            _ => anyhow::bail!("unexpected conversation: {:?}", last.name),
        };
        let delta = UnifiedResponse {
            tool_call: Some(serde_json::from_value(
                json!({"tool_call_index":0,"id":format!("call{n}"),"name":name,"arguments":args.to_string()}),
            )?),
            ..Default::default()
        };
        let end = UnifiedResponse {
            finish_reason: Some("tool_calls".into()),
            tool_call_completion: Some(serde_json::from_value(json!("normal_tool_use"))?),
            ..Default::default()
        };
        Ok(ModelStream::new(futures::stream::iter([
            Ok(delta),
            Ok(end),
        ])))
    }
}

fn fixture() -> Result<TempDir> {
    let dir = tempfile::tempdir()?;
    let repo = dir.path().join("repo");
    std::fs::create_dir(&repo)?;
    std::fs::write(repo.join("sample.txt"), "original")?;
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
        let status = create_command("git")
            .current_dir(&repo)
            .args(args)
            .status()?;
        ensure!(status.success(), "git fixture failed");
    }
    std::fs::write(repo.join("sample.txt"), "private uncommitted data")?;
    Ok(dir)
}

async fn open(dir: &TempDir, model: Arc<dyn ModelProvider>, io: Arc<Io>) -> Result<InstanceHost> {
    InstanceHost::open_local(
        &dir.path().join("state"),
        "local-agent",
        &BTreeMap::from([("sample".into(), dir.path().join("repo"))]),
        Policy {
            targets: vec![],
            project: Some(engine::ProjectGrant {
                id: "sample".into(),
                actors: vec!["fixture".into()],
            }),
            version: 1,
            actors: vec!["fixture".into()],
            workers: 1,
            paused: false,
        },
        model,
        io,
    )
    .await
}
fn input(host: &InstanceHost, id: &str, thread: &str) -> Result<()> {
    host.submit(&format!("receive-{id}"),Command::Receive(Incoming{target:None,delivery:id.into(),thread:thread.into(),actor:"fixture".into(),
        addressed:true,can_reply:true,text:"Please delegate this task. Change sample.txt to contain only the word edited using the Write tool. Read the result, then report ready with evidence.".into()}))?;
    host.submit(
        &format!("confirm-{id}"),
        Command::Confirm {
            delivery: id.into(),
        },
    )?;
    Ok(())
}
async fn until(host: &InstanceHost, condition: impl Fn(&Snapshot) -> bool) -> Result<()> {
    loop {
        let s = host.snapshot()?;
        ensure!(
            s.failed_effects.is_empty(),
            "failed effects: {:?}",
            s.failed_effects
        );
        if condition(&s) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
async fn drive(
    host: &InstanceHost,
    scenario: impl std::future::Future<Output = Result<()>>,
) -> Result<()> {
    let stop = CancellationToken::new();
    tokio::try_join!(host.serve(stop.clone()), async {
        scenario.await?;
        stop.cancel();
        Ok(())
    })?;
    Ok(())
}

#[test]
fn direct_conversation() -> Result<()> {
    isolated(
        "direct_conversation",
        async {
            use crate::agentic::agents::superagent::{MAIN, WORKER};
            use native::product::conversation::{admit, invoke, restore_bindings};
            let dir = fixture()?;
            let script = Arc::new(Script::default());
            let io = Io::new();
            let host = open(&dir, script.clone(), io.clone()).await?;
            let id = host.main_session();
            let workspace = host.main_workspace();
            let path = workspace.to_str();
            assert!(admit(id, MAIN, path, Some("t"), "hello").await.is_err());
            restore_bindings(&host)?;
            assert!(admit(id, WORKER, path, Some("t"), "hello").await.is_err());
            assert!(admit(id, MAIN, Some("/elsewhere"), Some("t"), "hello")
                .await
                .is_err());
            let turn = admit(id, MAIN, path, Some("t"), "delegate my request").await?;
            assert!(turn.catalog.iter().any(|n| n == "OrchestratorDecide"));
            assert!(check_tool(id, "t", MAIN, "OrchestratorDecide").is_err());
            assert!(check_tool(id, "t", MAIN, "OrchestratorTasks").is_ok());
            assert!(check_tool(id, "t", MAIN, "OrchestratorRequest").is_ok());
            assert_eq!(
                invoke(id, "t", "OrchestratorTasks", &json!({})).await?,
                Some(json!([]))
            );
            assert!(invoke(id, "t", "OrchestratorDecide", &json!({}))
                .await
                .is_err());
            assert!(invoke(id, "other", "OrchestratorRequest", &json!({}))
                .await?
                .is_none());
            assert!(
                invoke(id, "t", "OrchestratorRequest", &json!({"text":"override"}))
                    .await
                    .is_err()
            );
            assert!(io.requests.lock().unwrap().is_empty());
            invoke(id, "t", "OrchestratorRequest", &json!({})).await?;
            assert_eq!(
                *io.requests.lock().unwrap(),
                vec![("t".to_owned(), "delegate my request".to_owned())]
            );
            drop(turn);
            assert!(invoke(id, "t", "OrchestratorRequest", &json!({}))
                .await?
                .is_none());
            input(&host, "D1", "issue")?;
            script.resume.notify_one();
            drive(
                &host,
                until(&host, |s| {
                    !s.tickets.is_empty()
                        && s.pending_effects.is_empty()
                        && s.tickets[0].phase == Phase::Ready
                }),
            )
            .await?;
            let snapshot = host.snapshot()?;
            let a = &snapshot.tickets[0].assignment;
            let res = host.attempts(a.ticket)?[0].resources.clone().unwrap();
            let worker = &res.session;
            let path = res.workspace.as_deref();
            native::product::conversation::bind(&host, worker, Some(a.clone()))?;
            let turn = admit(worker, WORKER, path, Some("personal"), "why?").await?;
            for name in ["Read", "Write", "ExecCommand", "AgentSpawn"] {
                assert!(turn.catalog.iter().any(|t| t == name));
                assert!(check_tool(worker, "personal", WORKER, name).is_ok());
            }
            for name in [
                "AssignmentReport",
                "AssignmentContext",
                "AssignmentHandBack",
                "AssignmentAck",
            ] {
                assert!(turn.catalog.iter().any(|t| t == name));
                assert!(check_tool(worker, "personal", WORKER, name).is_err());
            }
            assert!(check_tool(worker, "forged", WORKER, "ExecCommand").is_err());
            assert_eq!(host.snapshot()?.revision, snapshot.revision);
            assert_eq!(io.posts.lock().unwrap().len(), 1);
            host.submit("stop", Command::Stop { ticket: a.ticket })?;
            assert!(check_tool(worker, "personal", WORKER, "ExecCommand").is_err());
            drop(turn);
            assert!(admit(worker, WORKER, path, Some("stopped"), "why?")
                .await
                .is_err());
            drop(host);
            assert!(admit(worker, WORKER, path, Some("offline"), "why?")
                .await
                .is_err());
            Ok(())
        },
        40,
    )
}

async fn controlled() -> Result<()> {
    let dir = fixture()?;
    let script = Arc::new(Script::default());
    let io = Io::new();
    let host = open(&dir, script.clone(), io.clone()).await?;
    let main = host.main_session().to_owned();
    assert!(open(&dir, script.clone(), io.clone()).await.is_err());
    assert!(host
        .submit(
            "forged",
            Command::Reply {
                text: "forged".into()
            }
        )
        .is_err());
    input(&host, "D1", "issue")?;
    drive(&host, async {
        script.worker_started.notified().await;
        input(&host, "D2", "chat")?;
        until(&host, |s| s.tickets.len() == 2).await?;
        let s = host.snapshot()?;
        assert_eq!(s.tickets[0].phase, Phase::Running);
        assert_eq!(s.tickets[1].phase, Phase::Queued);
        host.submit(
            "stop-queued",
            Command::Stop {
                ticket: s.tickets[1].assignment.ticket,
            },
        )?;
        script.resume.notify_one();
        until(&host, |s| {
            s.pending_effects.is_empty() && s.tickets[0].phase == Phase::Ready
        })
        .await
    })
    .await?;
    let ticket = host.snapshot()?.tickets[0].assignment.ticket;
    let res = host.attempts(ticket)?[0].resources.clone().unwrap();
    let tree = Path::new(res.workspace.as_ref().unwrap());
    assert_eq!(std::fs::read_to_string(tree.join("sample.txt"))?, "edited");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("repo/sample.txt"))?,
        "private uncommitted data"
    );
    assert_eq!(io.approved.load(Ordering::SeqCst), 2);
    assert_eq!(
        io.posts.lock().unwrap().as_slice(),
        [("D1".into(), "verified".into())]
    );
    drop(host);
    let host = open(&dir, script.clone(), io.clone()).await?;
    assert_eq!(host.main_session(), main);
    input(&host, "D1", "issue")?;
    input(&host, "D3", "issue")?;
    drive(&host, async {
        script.worker_started.notified().await;
        assert_eq!(host.snapshot()?.running[0].session, res.session);
        host.submit("stop-active", Command::Stop { ticket })?;
        until(&host, |s| s.tickets[0].phase == Phase::Stopped).await
    })
    .await?;
    assert_eq!(io.posts.lock().unwrap().len(), 1);
    Ok(())
}

// Keep global path managers, permissions, worktree registry and config in a
// child process with temporary roots, even if other tests run concurrently.
fn isolated(
    name: &str,
    scenario: impl std::future::Future<Output = Result<()>>,
    seconds: u64,
) -> Result<()> {
    if std::env::var("OBF_AGENT_TEST_CHILD").as_deref() == Ok(name) {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(3)
            .enable_all()
            .build()?;
        return rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(seconds), scenario).await?
        });
    }
    let root = tempfile::tempdir()?;
    let status = create_command(std::env::current_exe()?)
        .args([
            "--exact",
            &format!("superagent::tests::{name}"),
            "--include-ignored",
            "--nocapture",
        ])
        .env("OPENBITFUN_HOME", root.path().join("home"))
        .env("OPENBITFUN_USER_ROOT", root.path().join("config"))
        .env("OBF_AGENT_TEST_CHILD", name)
        .status()?;
    ensure!(status.success(), "isolated fixture failed");
    Ok(())
}

#[test]
fn native_roles() -> Result<()> {
    isolated("native_roles", controlled(), 45)
}

#[test]
#[ignore = "uses an explicitly selected configured model and a synthetic repository"]
fn live_model() -> Result<()> {
    isolated(
        "live_model",
        async {
            let path = std::env::var("OBF_AGENT_TEST_CONFIG")?;
            let config: Value = serde_json::from_slice(&std::fs::read(path)?)?;
            let ai = &config["ai"];
            let selected = ai["models"]
                .as_array()
                .context("models")?
                .iter()
                .find(|m| m["id"] == ai["default_models"]["primary"] && m["enabled"] == true)
                .context("no active primary model")?;
            let model: crate::service::config::types::AIModelConfig =
                serde_json::from_value(selected.clone())?;
            let client = AIClient::new(model.try_into().map_err(anyhow::Error::msg)?);
            let dir = fixture()?;
            let io = Io::new();
            let host = open(&dir, Arc::new(client), io.clone()).await?;
            input(&host, "live", "issue")?;
            drive(&host, async {
                until(&host, |s| {
                    s.pending_effects.is_empty() && !io.posts.lock().unwrap().is_empty()
                })
                .await
            })
            .await?;
            let s = host.snapshot()?;
            let t = s.tickets.first().context("model did not delegate")?;
            ensure!(t.phase == Phase::Ready, "worker status {:?}", t.phase);
            let res = host.attempts(t.assignment.ticket)?[0]
                .resources
                .clone()
                .unwrap();
            ensure!(
                std::fs::read_to_string(Path::new(&res.workspace.unwrap()).join("sample.txt"))?
                    .trim()
                    == "edited",
                "missing worker edit"
            );
            Ok(())
        },
        180,
    )
}

#[test]
fn recover_native_settlement() -> Result<()> {
    isolated(
        "recover_native_settlement",
        async {
            let dir = fixture()?;
            let script = Arc::new(Script::default());
            let io = Io::new();
            let host = open(&dir, script.clone(), io.clone()).await?;
            let db = dir.path().join("state/instance.sqlite");
            let saved = dir.path().join("before-report.sqlite");
            input(&host, "D1", "issue")?;
            drive(&host, async {
                script.worker_started.notified().await;
                // Capture the engine after Started, before the runtime produces
                // any result. Preserve the actual native records independently.
                rusqlite::Connection::open(&db)?
                    .execute("VACUUM INTO ?1", [saved.to_str().unwrap()])?;
                script.resume.notify_one();
                until(&host, |s| {
                    s.pending_effects.is_empty() && s.tickets[0].phase == Phase::Ready
                })
                .await
            })
            .await?;
            drop(host);
            assert!(!db.with_extension("sqlite-wal").exists());
            std::fs::rename(&db, dir.path().join("after.sqlite"))?;
            std::fs::rename(&saved, &db)?;
            let calls = script.calls.load(Ordering::SeqCst);
            let host = open(&dir, script.clone(), io).await?;
            let snapshot = host.snapshot()?;
            assert!(snapshot.running.is_empty());
            // No durable report was recorded. Never infer ready from a settled turn.
            assert_eq!(snapshot.tickets[0].phase, Phase::AwaitingReport);
            assert_eq!(snapshot.tickets[0].pending, 0);
            assert_eq!(script.calls.load(Ordering::SeqCst), calls);
            Ok(())
        },
        45,
    )
}

#[test]
fn inspection_worker_can_continue_work_but_cannot_dispatch() -> Result<()> {
    isolated(
        "inspection_worker_can_continue_work_but_cannot_dispatch",
        async {
            let dir = fixture()?;
            let io = Io::new();
            let script = Arc::new(Script {
                inspect: true,
                ..Default::default()
            });
            let host = open(&dir, script.clone(), io.clone()).await?;
            input(&host, "D", "thread")?;
            script.resume.notify_one();
            drive(&host, async {
                until(&host, |s| {
                    s.pending_effects.is_empty()
                        && s.tickets.first().is_some_and(|t| t.phase == Phase::Blocked)
                })
                .await
            })
            .await?;
            let s = host.snapshot()?;
            assert_eq!(s.tickets.len(), 1);
            let res = host.attempts(s.tickets[0].assignment.ticket)?[0]
                .resources
                .clone()
                .unwrap();
            use crate::agentic::agents::superagent::WORKER;
            native::product::conversation::restore_bindings(&host)?;
            let direct = admit_conversation(
                &res.session,
                WORKER,
                res.workspace.as_deref(),
                Some("direct"),
                "write sample.txt",
            )
            .await?;
            assert!(check_tool(&res.session, "direct", WORKER, "Read").is_ok());
            for name in ["Write", "ExecCommand", "AgentSpawn"] {
                assert!(direct.catalog.iter().any(|t| t == name));
                assert!(check_tool(&res.session, "direct", WORKER, name).is_ok());
            }
            assert!(check_tool(&res.session, "direct", WORKER, "AssignmentReport").is_err());
            drop(direct);
            assert!(check_tool(&res.session, "direct", WORKER, "Read").is_err());
            assert_eq!(
                std::fs::read_to_string(Path::new(&res.workspace.unwrap()).join("sample.txt"))?,
                "original"
            );
            assert_eq!(io.approved.load(Ordering::SeqCst), 0);
            assert_eq!(
                io.posts.lock().unwrap().as_slice(),
                [("D".into(), "verified".into())]
            );
            Ok(())
        },
        45,
    )
}

#[test]
fn task_directory_lifecycle() -> Result<()> {
    isolated(
        "task_directory_lifecycle",
        async {
            let dir = fixture()?;
            let script = Arc::new(Script {
                inspect: true,
                ..Default::default()
            });
            let open_empty = || {
                let root = dir.path().join("state");
                let model = script.clone();
                async move {
                    InstanceHost::open_local(
                        &root,
                        "local-agent",
                        &BTreeMap::new(),
                        Policy {
                            project: Some(engine::ProjectGrant {
                                id: "tasks".into(),
                                actors: vec!["fixture".into()],
                            }),
                            targets: vec![],
                            version: 1,
                            actors: vec!["fixture".into()],
                            workers: 1,
                            paused: false,
                        },
                        model,
                        Io::new(),
                    )
                    .await
                }
            };
            let host = open_empty().await?;
            input(&host, "D", "thread")?;
            let blocked = |s: &Snapshot| {
                s.pending_effects.is_empty()
                    && s.tickets.first().is_some_and(|t| t.phase == Phase::Blocked)
            };
            script.resume.notify_one();
            drive(&host, until(&host, blocked)).await?;
            let t = host.snapshot()?.tickets.remove(0);
            let id = t.assignment.ticket;
            let (first, path) = host.verified_workspace(&t.assignment).await?;
            assert!(
                first.baseline.is_none()
                    && path.starts_with(host.main_workspace().parent().unwrap().join("work"))
            );
            assert!(!path.join(".git").exists() && !path.join("sample.txt").exists());
            std::fs::write(path.join("note"), "keep")?;
            assert!(host.cleanup_directory(id, 1, t.revision).await.is_err());
            drop(host);
            let host = open_empty().await?;
            host.submit(
                "resume",
                Command::Signal {
                    assignment: t.assignment.clone(),
                    text: "continue".into(),
                    report_only: false,
                },
            )?;
            script.resume.notify_one();
            drive(&host, until(&host, blocked)).await?;
            assert_eq!(host.verified_workspace(&t.assignment).await?.0, first);
            host.submit("fresh", Command::Retry { ticket: id })?;
            script.resume.notify_one();
            drive(&host, until(&host, blocked)).await?;
            let current = host.snapshot()?.tickets.remove(0);
            let (next, other) = host.verified_workspace(&current.assignment).await?;
            assert_ne!(next.session, first.session);
            assert_ne!(other, path);
            assert!(!other.join("note").exists());
            assert!(host.cleanup_directory(id, 1, t.revision).await.is_err());
            #[cfg(unix)]
            {
                let saved = path.with_extension("saved");
                std::fs::rename(&path, &saved)?;
                std::os::unix::fs::symlink(&other, &path)?;
                assert!(host
                    .cleanup_directory(id, 1, current.revision)
                    .await
                    .is_err());
                std::fs::remove_file(&path)?;
                std::fs::rename(&saved, &path)?;
            }
            assert_eq!(std::fs::read_to_string(path.join("note"))?, "keep");
            host.cleanup_directory(id, 1, current.revision).await?;
            assert!(!path.exists() && other.is_dir());
            host.submit("stop", Command::Stop { ticket: id })?;
            host.cleanup_directory(id, 2, host.snapshot()?.tickets[0].revision)
                .await?;
            assert!(!other.exists() && host.main_workspace().is_dir());
            Ok(())
        },
        45,
    )
}
