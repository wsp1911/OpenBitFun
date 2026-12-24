//! The normal product UI reads the standard session stream directly. A second
//! process uses the owning coordinator's relay observer. Standalone SDK sessions
//! use their private journal and an in-flight observer.
//! No client-supplied path is used for reading a transcript.
use super::*;
use openbitfun_agent::{ToolOutcome, TurnEvent};
use openbitfun_core::superagent::TurnObserver;
use openbitfun_services_core::{
    json_store::JsonFileStore,
    session::{
        SessionStorageLayout, StoredDialogTurnFile, TurnStatus, SESSION_STORAGE_SCHEMA_VERSION,
    },
    workspace_identity::{
        local_workspace_runtime_key, local_workspace_stable_storage_id,
        normalize_local_workspace_root_for_stable_id,
    },
};
use serde::Serialize;
use serde_json::{json, Value};
use std::sync::Mutex;
use uuid::Uuid;

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Row {
    pub instance: String,
    pub session_id: String,
    pub workspace_id: String,
    pub workspace: PathBuf,
    pub title: String,
    pub ticket: Option<u64>,
    pub generation: Option<u64>,
    pub current: bool,
    pub phase: Option<engine::Phase>,
    #[serde(default)]
    pub product: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct_agent: Option<String>,
    pub running: bool,
    pub can_send: bool,
    pub can_answer: bool,
    pub revision: u64,
    pub online: bool,
}
impl Row {
    pub(super) fn new(instance: &str, session: String, workspace: PathBuf) -> Result<Self> {
        let norm =
            normalize_local_workspace_root_for_stable_id(&workspace).map_err(anyhow::Error::msg)?;
        Ok(Self {
            instance: instance.into(),
            session_id: session,
            workspace_id: local_workspace_stable_storage_id(&norm),
            workspace,
            title: format!("SuperAgent · {instance}"),
            ticket: None,
            generation: None,
            current: true,
            phase: None,
            product: false,
            direct_agent: None,
            running: false,
            can_send: true,
            can_answer: false,
            revision: 0,
            online: true,
        })
    }
    pub(super) fn offline(&mut self) {
        self.online = false;
        self.running = false;
        self.can_send = false;
        self.can_answer = false;
    }
}

fn input(context: &Value) -> Option<String> {
    if let Some(review) = context.pointer("/Review/ticket") {
        let text = review
            .pointer("/report/summary")
            .or_else(|| review.get("objective"))?
            .as_str()?;
        return Some(format!(
            "#{} · {text}",
            review.pointer("/assignment/ticket")?.as_u64()?
        ));
    }
    let mut lines = vec![];
    for source in context["sources"].as_array().into_iter().flatten() {
        let thread = &source["thread"];
        for part in [&thread["url"], &thread["title"], &thread["topic"]["text"]] {
            if let Some(text) = part
                .as_str()
                .filter(|s| !s.is_empty() && !lines.contains(s))
            {
                lines.push(text);
            }
        }
    }
    if let Some(goal) = context
        .pointer("/mandate/goal/objective")
        .and_then(Value::as_str)
    {
        lines.push(goal);
    }
    let requests = context
        .pointer("/Evaluate/requests")
        .or_else(|| context.get("inputs"))?;
    for request in requests.as_array()? {
        if let Some(text) = request["text"].as_str().filter(|s| !lines.contains(s)) {
            lines.push(text);
        }
    }
    (!lines.is_empty()).then(|| lines.join("\n\n"))
}

// Bound previews on the wire without truncating the native journal.
fn preview(v: &Value) -> Value {
    let text = if let Some(s) = v.as_str() {
        std::borrow::Cow::Borrowed(s)
    } else {
        std::borrow::Cow::Owned(v.to_string())
    };
    if text.len() <= 8192 {
        v.clone()
    } else {
        json!(format!("{}…", text.chars().take(2048).collect::<String>()))
    }
}
fn project(file: StoredDialogTurnFile, session: &str) -> Result<Value> {
    let turn = file.turn;
    ensure!(
        file.schema_version <= SESSION_STORAGE_SCHEMA_VERSION && turn.session_id == session,
        "invalid managed session record"
    );
    let status = match turn.status {
        TurnStatus::Completed => "done",
        TurnStatus::Error => "failed",
        TurnStatus::Cancelled => "cancelled",
        TurnStatus::InProgress => "active",
    };
    let mut items = vec![];
    let mut prompt = turn.user_message.content;
    let mut reply = None;
    for round in turn.model_rounds {
        let index = round.round_index;
        let mut ordered = Vec::new();
        for text in round.text_items {
            ordered.push((
                text.order_index,
                json!({"kind":"text","id":text.id,"text":text.content,"roundIndex":index}),
            ));
        }
        for t in round.tool_items {
            let args = &t.tool_call.input;
            let result = t.tool_result.as_ref();
            let success = result.map(|r| r.success);
            let status = match success {
                Some(true) => "completed",
                Some(false) => "failed",
                None => t.status.as_deref().unwrap_or("running"),
            };
            let context = matches!(
                t.tool_name.as_str(),
                "OrchestratorContext" | "AssignmentContext"
            );
            if context {
                if let Some(text) = result.and_then(|r| input(&r.result)) {
                    prompt = text;
                }
            } else if success == Some(true) {
                let text = match t.tool_name.as_str() {
                    "OrchestratorDecide" | "OrchestratorReply" => args["text"].as_str(),
                    "AssignmentReport" => args["summary"].as_str(),
                    _ => None,
                };
                if let Some(text) = text {
                    reply = Some((index, text.to_owned()));
                }
            }
            ordered.push((t.order_index,json!({"kind":"tool","roundIndex":index,"tool":{
                "id":t.tool_call.id,"name":t.tool_name,"input":preview(args),"status":status,"success":success,
                "result":result.filter(|_|!context).map(|r|preview(&r.result)),"error":result.and_then(|r|r.error.as_deref()),
                "startMs":t.start_time,"durationMs":t.duration_ms
            }})));
        }
        ordered.sort_by_key(|(pos, _)| *pos);
        items.extend(ordered.into_iter().map(|(_, item)| item));
    }
    if let Some((index, text)) = reply {
        if !items.iter().any(|i| i["text"] == text) {
            items.push(json!({"kind":"text","roundIndex":index,"id":format!("{}-reply",turn.turn_id),"text":text}));
        }
    }
    Ok(
        json!({"turnId":turn.turn_id,"turnIndex":turn.turn_index,"kind":"user_dialog","status":status,"settled":status!="active",
        "user":{"text":prompt,"id":turn.user_message.id,"timestampMs":turn.start_time},"items":items,
        "startTimeMs":turn.start_time,"assistantTimestampMs":turn.end_time.unwrap_or(turn.start_time),
        "durationMs":turn.duration_ms,"error":turn.error}),
    )
}

/// A second local host cannot subscribe to this process's event queue.
/// Read one bounded page from the coordinator without taking a writer lease.
pub(super) async fn product_page(
    row: &Row,
    before: Option<usize>,
    cursor: Option<&str>,
) -> Result<Value> {
    use openbitfun_core::agentic::{
        coordination::get_global_coordinator, core::SessionConfig, session::CoreSessionStorePort,
    };
    use openbitfun_core::product_runtime::list_pending_external_permissions;
    use sha2::{Digest, Sha256};
    let co = get_global_coordinator().context("Session owner unavailable")?;
    let storage = CoreSessionStorePort::resolve_storage_path_for_config(&SessionConfig {
        workspace_id: Some(row.workspace_id.clone()),
        ..Default::default()
    })
    .await
    .context("Managed workspace storage unavailable")?;
    ensure!(
        storage.requested_workspace_path == row.workspace && !storage.is_remote_storage(),
        "Managed workspace changed"
    );
    // Keep the coordinator's full relay/recovery future out of every IPC
    // connection's state machine, including hosts with optional MCP providers.
    let read: std::pin::Pin<Box<dyn std::future::Future<Output = _> + Send + '_>> = Box::pin(
        co.load_relay_history_turn(&storage.effective_storage_path, &row.session_id, before),
    );
    let (turns, next) = read.await?;
    let turns = turns
        .into_iter()
        .map(|turn| project(StoredDialogTurnFile::new(turn), &row.session_id))
        .collect::<Result<Vec<_>>>()?;
    let permissions = list_pending_external_permissions(&row.session_id)
        .map_err(anyhow::Error::msg)?
        .into_iter()
        .map(|(permission, agent, action, resources)| {
            json!({
                "permission": permission, "action": action, "resources": resources,
                "details": {"agent": agent}
            })
        })
        .collect::<Vec<_>>();
    let mut page =
        json!({"row":row,"turns":turns,"earlier":next.is_some(),"permissions":permissions});
    let bytes = serde_json::to_vec(&page)?;
    ensure!(
        bytes.len() < 12 * 1024 * 1024,
        "Managed session turn exceeds display limit"
    );
    let version = format!("{:x}", Sha256::digest(bytes));
    if before.is_none() && cursor == Some(&version) {
        return Ok(Value::Null);
    }
    page["cursor"] = Value::String(version);
    Ok(page)
}

struct Active {
    id: String,
    start: u64,
    prompt: String,
    items: Vec<Value>,
    version: u64,
    index: Option<usize>,
}
impl Active {
    fn update(&mut self, event: &TurnEvent) {
        match event {
            TurnEvent::TextDelta { text, .. } => {
                if let Some(Value::String(s)) =
                    self.items.last_mut().and_then(|item| item.get_mut("text"))
                {
                    s.push_str(text);
                } else {
                    self.items.push(json!({"kind":"text","roundIndex":0,"id":format!("{}-{}",self.id,self.items.len()),"text":text}));
                }
            }
            TurnEvent::ToolStarted { call }
            | TurnEvent::ToolCallDetected { call, .. }
            | TurnEvent::ToolFinished { call, .. }
            | TurnEvent::ToolProgress { call, .. }
            | TurnEvent::ToolCallInterrupted { call, .. }
            | TurnEvent::ToolArgumentsDelta { call, .. } => {
                let pos = self
                    .items
                    .iter()
                    .position(|i| i["tool"]["id"] == call.tool_call_id)
                    .unwrap_or_else(|| {
                        self.items.push(json!({
                            "kind":"tool","roundIndex":0,
                            "tool":{"name":call.tool_name,"id":call.tool_call_id,"status":"running"}
                        }));
                        self.items.len() - 1
                    });
                let tool = &mut self.items[pos]["tool"];
                match event {
                    TurnEvent::ToolFinished { outcome, .. } => {
                        let ok = matches!(
                            outcome,
                            ToolOutcome::Completed | ToolOutcome::Recorded { is_error: false }
                        );
                        tool["status"] = json!(if ok { "completed" } else { "failed" });
                        tool["success"] = json!(ok);
                    }
                    TurnEvent::ToolCallInterrupted { reason, .. } => {
                        tool["status"] = json!("cancelled");
                        tool["error"] = json!(reason);
                    }
                    TurnEvent::ToolProgress { message, .. } => {
                        tool["result"] = preview(&json!(message))
                    }
                    TurnEvent::ToolArgumentsDelta {
                        text, is_snapshot, ..
                    } => {
                        if *is_snapshot || !tool["inputPreview"].is_string() {
                            tool["inputPreview"] = json!("");
                        }
                        if let Value::String(s) = &mut tool["inputPreview"] {
                            if s.len() < 8192 {
                                s.extend(text.chars().take(8192 - s.len()));
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => return,
        }
        self.version += 1;
    }
    fn view(&self, index: usize) -> Value {
        json!({"turnId":self.id,"turnIndex":index,"kind":"user_dialog","status":"active","settled":false,
            "user":{"text":self.prompt,"id":self.id,"timestampMs":self.start},"items":self.items,
            "startTimeMs":self.start,"assistantTimestampMs":self.start})
    }
}

#[derive(Default)]
struct State {
    active: BTreeMap<String, Active>,
    completed: BTreeMap<String, String>,
}
#[derive(Clone)]
pub(super) struct Streams {
    root: PathBuf,
    epoch: String,
    state: Arc<Mutex<State>>,
}
struct Observer {
    state: Arc<Mutex<State>>,
    session: String,
    turn: String,
}
impl TurnObserver for Observer {
    fn event(&mut self, event: &TurnEvent) {
        if let Ok(mut state) = self.state.lock() {
            if let Some(active) = state
                .active
                .get_mut(&self.session)
                .filter(|a| a.id == self.turn)
            {
                active.update(event);
            }
        }
    }
}
impl Drop for Observer {
    fn drop(&mut self) {
        if let Ok(mut state) = self.state.lock() {
            if state
                .active
                .get(&self.session)
                .is_some_and(|a| a.id == self.turn)
            {
                state.active.remove(&self.session);
                state
                    .completed
                    .insert(self.session.clone(), self.turn.clone());
            }
        }
    }
}
impl Streams {
    pub(super) fn new(root: PathBuf) -> Self {
        Self {
            root,
            epoch: Uuid::new_v4().to_string(),
            state: Default::default(),
        }
    }
    pub(super) fn offline(root: PathBuf) -> Self {
        Self {
            epoch: "offline".into(),
            ..Self::new(root)
        }
    }

    pub(super) fn begin(
        &self,
        session: &str,
        turn: &str,
        effect: &engine::Effect,
    ) -> Option<Box<dyn TurnObserver>> {
        let context = match effect {
            engine::Effect::WakeMain(main) => json!(main),
            engine::Effect::SubmitInputs { context, .. } => json!(context),
            _ => return None,
        };
        self.state.lock().ok()?.active.insert(
            session.into(),
            Active {
                id: turn.into(),
                start: store::now() as u64 * 1000,
                prompt: input(&context).unwrap_or_default(),
                items: vec![],
                version: 0,
                index: None,
            },
        );
        Some(Box::new(Observer {
            state: self.state.clone(),
            session: session.into(),
            turn: turn.into(),
        }))
    }
    pub(super) fn running(&self, session: &str) -> bool {
        self.state
            .lock()
            .is_ok_and(|s| s.active.contains_key(session))
    }
    pub(super) fn cursor(&self, session: &str) -> Result<String> {
        let state = self
            .state
            .lock()
            .map_err(|_| anyhow!("session observation unavailable"))?;
        let settled = state
            .completed
            .get(session)
            .map(String::as_str)
            .unwrap_or("");
        Ok(match state.active.get(session) {
            Some(active) => format!("{}/{settled}/{}/{}", self.epoch, active.id, active.version),
            None => format!("{}/{settled}", self.epoch),
        })
    }
    // An observer already holding this exact turn only needs a fresh tail,
    // even for tool events. After a restart or settlement reload from disk.
    pub(super) fn tail(&self, session: &str, previous: &str) -> Option<Value> {
        let state = self.state.lock().ok()?;
        let active = state.active.get(session)?;
        let settled = state
            .completed
            .get(session)
            .map(String::as_str)
            .unwrap_or("");
        let prefix = format!("{}/{settled}/{}/", self.epoch, active.id);
        if !previous.starts_with(&prefix) {
            return None;
        }
        Some(json!({"tail":active.view(active.index?)}))
    }

    pub(super) async fn page(&self, row: &Row, before: Option<usize>) -> Result<Value> {
        let session = &row.session_id;
        Uuid::parse_str(session).context("invalid session identity")?;
        let norm = normalize_local_workspace_root_for_stable_id(&row.workspace)
            .map_err(anyhow::Error::msg)?;
        ensure!(
            row.workspace_id == local_workspace_stable_storage_id(&norm),
            "managed workspace changed"
        );
        let layout = SessionStorageLayout::new(
            self.root
                .join("projects")
                .join(local_workspace_runtime_key(&norm))
                .join("sessions"),
        );
        ensure!(
            layout.metadata_path(session).is_file(),
            "managed session metadata unavailable"
        );
        let paths = layout.list_indexed_turn_paths(session).await?;
        let end = before.map_or(paths.len(), |limit| {
            paths.partition_point(|(i, _)| *i < limit)
        });
        let mut turns = vec![];
        let mut bytes = 0;
        for (_, path) in paths[..end].iter().rev().take(16) {
            let file = JsonFileStore
                .read_optional::<StoredDialogTurnFile>(path)
                .await?
                .context("managed turn unavailable")?;
            let turn = project(file, session)?;
            let size = serde_json::to_vec(&turn)?.len();
            ensure!(size < 8 * 1024 * 1024, "managed turn exceeds display limit");
            if bytes + size > 2 * 1024 * 1024 && !turns.is_empty() {
                break;
            }
            bytes += size;
            turns.push(turn);
        }
        turns.reverse();
        let earlier = end > turns.len();
        if before.is_none() {
            let mut guard = self
                .state
                .lock()
                .map_err(|_| anyhow!("session observation unavailable"))?;
            if let Some(active) = guard.active.get_mut(session) {
                let persisted = turns.last().filter(|t| t["turnId"] == active.id);
                if !persisted.is_some_and(|t| t["settled"] == true) {
                    let index = if persisted.is_some() {
                        turns.pop();
                        paths.last().context("missing managed turn path")?.0
                    } else {
                        paths.last().map_or(0, |(i, _)| i + 1)
                    };
                    active.index = Some(index);
                    turns.push(active.view(index));
                }
            }
        }
        Ok(json!({"turns":turns,"earlier":earlier}))
    }
}
