//! Device-local SuperAgent with polling, WebSocket and authenticated webhook intake.
use anyhow::{anyhow, ensure, Context, Result};
use async_trait::async_trait;
use openbitfun_agent::{CancellationToken, ModelProvider};
use openbitfun_core::superagent::{engine, InstanceHost, InstanceIo};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    io::IsTerminal,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use store::Queue;
use threadport::Binding;
use tokio::task::JoinSet;
use webhooks::Hooks;

mod activity;
mod delivery;
mod feishu;
mod github;
mod management;
mod owner;
mod transcript;
mod worker_shell;
pub use management::DeviceSuperAgentRequest;
pub use owner::{boot, control, shutdown};
mod operator;
mod sessions;
mod store;
#[cfg(test)]
mod tests;
mod webhooks;

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(default = "default_instance")]
    instance: String,
    state_root: Option<PathBuf>,
    work_root: Option<PathBuf>,
    #[serde(default)]
    repositories: BTreeMap<String, PathBuf>,
    port: u16,
    model: String,
    policy: engine::Policy,
    bindings: Vec<Binding>,
}

fn default_instance() -> String {
    "default".into()
}

fn default_state_root() -> Result<PathBuf> {
    Ok(openbitfun_core::infrastructure::try_get_path_manager_arc()?
        .product_home_dir()
        .join("superagents"))
}

// Threadport can route to other sessions, but SuperAgent only exposes the
// current main session. Never redirect an existing binding into a new audience.
fn main_target(instance: &str, bindings: &[Binding]) -> Result<String> {
    let target = format!("superagent:{instance}");
    for binding in bindings {
        ensure!(
            binding.target == target,
            "Binding '{}' must use this SuperAgent's main session. Remove and re-add the binding.",
            binding.id
        );
    }
    Ok(target)
}

impl Config {
    async fn instance_dir(&self) -> Result<PathBuf> {
        ensure!(
            !self.instance.is_empty()
                && self
                    .instance
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')),
            "instance ID must contain only ASCII letters, numbers, hyphens or underscores"
        );
        ensure!(
            self.repositories.is_empty()
                || self
                    .repositories
                    .keys()
                    .eq(self.policy.project.iter().map(|g| &g.id)),
            "legacy repository must match the default grant"
        );
        let base = match &self.state_root {
            Some(path) => path.clone(),
            None => default_state_root()?,
        };
        ensure!(base.is_absolute(), "absolute state_root required");
        tokio::fs::create_dir_all(&base).await?;
        let state = std::fs::canonicalize(base)?.join(&self.instance);
        for path in self.repositories.values() {
            ensure!(path.is_absolute(), "absolute repository path required");
            let repo = std::fs::canonicalize(path)?;
            ensure!(
                !state.starts_with(&repo) && !repo.starts_with(&state),
                "instance directory and repository must be separate"
            );
        }
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.recursive(true).create(&state)?;
        ensure!(
            std::fs::canonicalize(&state)? == state,
            "invalid instance directory"
        );
        Ok(state)
    }

    async fn read(path: &Path) -> Result<Self> {
        let config: Self = serde_json::from_slice(&tokio::fs::read(path).await?)?;
        main_target(&config.instance, &config.bindings)?;
        Ok(config)
    }
    async fn reload_bindings(&self, path: &Path) -> Result<Vec<Binding>> {
        let mut next = Self::read(path).await?;
        let bindings = std::mem::replace(&mut next.bindings, self.bindings.clone());
        ensure!(
            next == *self,
            "restart required for changes outside bindings"
        );
        for rule in bindings.iter().filter(|r| r.enabled) {
            ensure!(
                self.bindings.iter().any(|old| old.enabled
                    && old.connection == rule.connection
                    && (!rule.reply || old.reply)),
                "restart required to enable a new source or sender"
            );
        }
        Ok(bindings)
    }
}

async fn wait(stop: &CancellationToken) {
    tokio::select! {
        _ = stop.cancelled() => {},
        _ = tokio::time::sleep(Duration::from_millis(200)) => {},
    }
}

async fn intake(queue: Queue, host: InstanceHost, stop: CancellationToken) -> Result<()> {
    while !stop.is_cancelled() {
        let accepted = queue.accept_one(&host).await?;
        let reported = queue.run(store::Bridge::flush).await?;
        if !accepted && !reported {
            wait(&stop).await;
        }
    }
    Ok(())
}

struct Service {
    feishu: Option<feishu::Connection>,
    github: Option<Arc<github::Connection>>,
    host: InstanceHost,
    io: Arc<operator::LocalIo>,
    sessions: PathBuf,
    console: Option<(Config, PathBuf)>,
    model: Arc<dyn ModelProvider>,
}
impl Service {
    async fn open(
        cfg: &Config,
        model: Arc<dyn ModelProvider>,
        console_path: Option<PathBuf>,
        sources: Vec<(String, String)>,
    ) -> Result<Self> {
        Self::open_models(
            cfg,
            model.clone(),
            model,
            console_path,
            sources,
            false,
            None,
        )
        .await
    }
    async fn open_models(
        cfg: &Config,
        model: Arc<dyn ModelProvider>,
        worker: Arc<dyn ModelProvider>,
        console_path: Option<PathBuf>,
        sources: Vec<(String, String)>,
        managed: bool,
        models: Option<(String, String)>,
    ) -> Result<Self> {
        let state = cfg.instance_dir().await?;
        let queue = Queue::open(&state, &cfg.instance)?;
        queue
            .run(move |b| b.bind_sources(&sources, managed))
            .await?;
        let io = Arc::new(operator::LocalIo {
            work_root: cfg.work_root.clone(),
            models,
            github: Default::default(),
            queue: queue.clone(),
            readers: Default::default(),
            transcripts: transcript::Streams::new(state.clone()),
            interactive: managed || console_path.is_some(),
            console_enabled: console_path.is_some(),
            pending: Default::default(),
        });
        let host = InstanceHost::open_with_models(
            &state,
            &cfg.instance,
            &cfg.repositories,
            cfg.policy.clone(),
            model.clone(),
            worker,
            io.clone(),
        )
        .await?;
        queue.configure(&host, cfg.bindings.clone()).await?;
        // Finish interrupted outbox handoffs before a sender may claim them.
        while queue.run(store::Bridge::flush).await? {}
        Ok(Self {
            github: None,
            feishu: None,
            host,
            io,
            console: console_path.map(|path| (cfg.clone(), path)),
            sessions: state.join("ordinary"),
            model,
        })
    }

    async fn serve(
        self,
        mut hooks: Hooks,
        listener: Option<tokio::net::TcpListener>,
        stop: CancellationToken,
    ) -> Result<()> {
        self.io
            .readers
            .set(std::mem::take(&mut hooks.readers))
            .map_err(|_| anyhow!("source readers already installed"))?;
        let mut jobs = JoinSet::new();
        let queue = self.io.queue.clone();
        if let Some(feishu) = self.feishu {
            jobs.spawn(feishu.run(queue.clone(), stop.clone()));
        }
        if let Some(gh) = self.github {
            jobs.spawn(gh.run(queue.clone(), self.host.clone(), stop.clone()));
        }
        if let Some(listener) = listener {
            let router = hooks.router(queue.clone());
            let http_stop = stop.clone();
            jobs.spawn(async move {
                axum::serve(listener, router)
                    .with_graceful_shutdown(http_stop.cancelled_owned())
                    .await?;
                Ok(())
            });
        }
        for (id, sender) in hooks.senders {
            jobs.spawn(webhooks::outbound(
                queue.clone(),
                self.host.clone(),
                id,
                sender,
                stop.clone(),
            ));
        }
        if let Some((config, path)) = self.console {
            let host = self.host.clone();
            let token = stop.clone();
            let io = self.io.clone();
            jobs.spawn(async move { io.console(host, token, config, path).await });
        }
        jobs.spawn(sessions::serve(
            queue.clone(),
            self.sessions,
            self.model,
            stop.clone(),
        ));
        jobs.spawn(intake(queue, self.host.clone(), stop.clone()));
        let driver = stop.clone();
        jobs.spawn(async move { self.host.serve(driver).await });
        let mut result = Ok(());
        while let Some(done) = jobs.join_next().await {
            stop.cancel();
            result = result.and(done.map_err(anyhow::Error::from).and_then(|r| r));
        }
        result
    }
}

pub async fn standalone() -> Result<()> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let (path, interactive) = match args.as_slice() {
        [path] => (path, false),
        [path, flag] if flag == "--console" => (path, true),
        _ => anyhow::bail!("Usage: openbitfun-device-superagent CONFIG.json [--console]"),
    };
    ensure!(
        !interactive || std::io::stdin().is_terminal(),
        "console requires an interactive terminal"
    );
    let path = PathBuf::from(path);
    let cfg = Config::read(&path).await?;
    openbitfun_services_core::tls_provider::ensure_ring_crypto_provider();
    let hooks = Hooks::configured(&cfg.bindings)?;
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, cfg.port)).await?;
    openbitfun_core::service::config::initialize_global_config().await?;
    use openbitfun_core::infrastructure::ai::AIClientFactory;
    AIClientFactory::initialize_global().await?;
    let model = AIClientFactory::get_global()
        .await?
        .get_client_resolved(&cfg.model)
        .await?;
    let service = Service::open(
        &cfg,
        model,
        interactive.then_some(path),
        hooks.identities.clone(),
    )
    .await?;
    let stop = CancellationToken::new();
    let signal = stop.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            signal.cancel();
        }
    });
    eprintln!(
        "SuperAgent {} listening on {} with workspace {}",
        service.host.instance_id(),
        listener.local_addr()?,
        service.host.main_workspace().display()
    );
    service.serve(hooks, Some(listener), stop).await
}
