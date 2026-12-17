//! One local, authenticated webhook listener and an embedded project host.
use anyhow::{anyhow, ensure, Context, Result};
use async_trait::async_trait;
use openbitfun_agent::{CancellationToken, ModelProvider};
use openbitfun_core::project_agent::{engine, ProjectHost, ProjectIo};
use serde::Deserialize;
use std::{
    io::IsTerminal,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use store::Queue;
use threadport::Binding;
use tokio::task::JoinSet;
use webhooks::Hooks;

mod operator;
mod sessions;
mod store;
#[cfg(test)]
mod tests;
mod webhooks;

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Config {
    project: String,
    repository: PathBuf,
    state: PathBuf,
    port: u16,
    model: String,
    policy: engine::Policy,
    bindings: Vec<Binding>,
}

impl Config {
    async fn read(path: &Path) -> Result<Self> {
        Ok(serde_json::from_slice(&tokio::fs::read(path).await?)?)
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

async fn intake(queue: Queue, host: ProjectHost, stop: CancellationToken) -> Result<()> {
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
    host: ProjectHost,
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
        ensure!(
            cfg.repository.is_absolute() && cfg.state.is_absolute(),
            "absolute paths required"
        );
        let repo = std::fs::canonicalize(&cfg.repository)?;
        tokio::fs::create_dir_all(&cfg.state).await?;
        let state = std::fs::canonicalize(&cfg.state)?;
        ensure!(
            !state.starts_with(&repo),
            "channel state must be outside the checkout"
        );
        let queue = Queue::open(&state, &cfg.project)?;
        queue.run(move |b| b.bind_sources(&sources)).await?;
        let io = Arc::new(operator::LocalIo {
            queue: queue.clone(),
            interactive: console_path.is_some(),
            pending: Default::default(),
        });
        let host = ProjectHost::open_local(
            &state.join("project"),
            &repo,
            &cfg.project,
            cfg.policy.clone(),
            model.clone(),
            io.clone(),
        )
        .await?;
        let stored = host.snapshot()?.policy;
        if stored != cfg.policy {
            ensure!(
                cfg.policy.version > stored.version,
                "policy changes require a higher version"
            );
            host.submit(
                &format!("policy/{}", cfg.policy.version),
                engine::Command::SetPolicy(cfg.policy.clone()),
            )?;
        }
        queue.configure(&host, cfg.bindings.clone()).await?;
        // Finish interrupted outbox handoffs before a sender may claim them.
        while queue.run(store::Bridge::flush).await? {}
        Ok(Self {
            host,
            io,
            console: console_path.map(|path| (cfg.clone(), path)),
            sessions: state.join("ordinary"),
            model,
        })
    }

    async fn serve(
        self,
        hooks: Hooks,
        listener: tokio::net::TcpListener,
        stop: CancellationToken,
    ) -> Result<()> {
        let mut jobs = JoinSet::new();
        let queue = self.io.queue.clone();
        let router = hooks.router(queue.clone());
        let http_stop = stop.clone();
        jobs.spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(http_stop.cancelled_owned())
                .await?;
            Ok(())
        });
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

#[tokio::main]
async fn main() -> Result<()> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let (path, interactive) = match args.as_slice() {
        [path] => (path, false),
        [path, flag] if flag == "--console" => (path, true),
        _ => anyhow::bail!("Usage: openbitfun-project-agent CONFIG.json [--console]"),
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
    eprintln!("Project inbox listening on {}", listener.local_addr()?);
    service.serve(hooks, listener, stop).await
}
