//! Named ordinary sessions use the embedded runtime with a separate data root.
//! No project authority, dynamic tools, or access to the project checkout.
use super::*;
use openbitfun_agent::{
    AgentBuilder, ModelMessage, ModelStream, PermissionReply, ToolDefinition, TurnEvent,
    TurnOutcome,
};
use openbitfun_services_core::json_store::JsonFileStore;

struct Chat(Arc<dyn ModelProvider>);
#[async_trait]
impl ModelProvider for Chat {
    fn model_id(&self) -> &str {
        self.0.model_id()
    }
    fn stream_idle_timeout(&self) -> Option<Duration> {
        self.0.stream_idle_timeout()
    }
    async fn stream(
        &self,
        messages: Vec<ModelMessage>,
        _: Vec<ToolDefinition>,
    ) -> Result<ModelStream> {
        self.0.stream(messages, vec![]).await
    }
}

async fn run_session(
    root: &Path,
    target: &str,
    body: String,
    model: Arc<dyn ModelProvider>,
) -> Result<String> {
    let workspace = root.join("empty");
    tokio::fs::create_dir_all(&workspace).await?;
    let agent = AgentBuilder::from_provider(Chat(model)).open(&workspace, root)?;
    let path = root.join("sessions.json");
    let mut sessions = JsonFileStore
        .read_optional::<std::collections::BTreeMap<String, String>>(&path)
        .await?
        .unwrap_or_default();
    let session = if let Some(id) = sessions.get(target) {
        agent.restore_session(id).await?
    } else {
        let s = agent.create_session(target).await?;
        sessions.insert(target.to_owned(), s.id().to_owned());
        JsonFileStore.write_atomic_strict(&path, &sessions).await?;
        s
    };
    let mut handle = session.start_turn(body, CancellationToken::new()).await;
    while let Some(event) = handle.next_event().await {
        let requests = match event {
            TurnEvent::PermissionRequested(req) => vec![req],
            TurnEvent::Lagged { .. } => handle.pending_permissions().await,
            _ => continue,
        };
        for req in requests {
            handle
                .reply(&req.request_id, PermissionReply::Reject { feedback: None })
                .await?;
        }
    }
    match handle.wait().await.outcome {
        TurnOutcome::Completed(text) => Ok(text),
        _ => anyhow::bail!("session turn requires inspection"),
    }
}

pub(crate) async fn serve(
    q: Queue,
    root: PathBuf,
    model: Arc<dyn ModelProvider>,
    stop: CancellationToken,
) -> Result<()> {
    while !stop.is_cancelled() {
        let Some((id, target, body)) = q.run(|b| b.claim_ordinary()).await? else {
            wait(&stop).await;
            continue;
        };
        let result = run_session(&root, &target, body, model.clone()).await;
        if result.is_err() {
            eprintln!("Ordinary delivery requires inspection: {id}");
        }
        q.run(move |b| b.settle_ordinary(&id, result.ok().as_deref()))
            .await?;
    }
    Ok(())
}
