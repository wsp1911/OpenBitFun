//! Device-owned GitHub credentials, identity grants and durable intake.
//! Transport details and normalization are shared with non-OpenBitFun hosts.
use super::*;
use openbitfun_services_core::{
    credential_vault::CredentialVault, process_manager::create_tokio_command,
};
use rusqlite::params;
use serde::Serialize;
use serde_json::{json, Value};
use threadport_webhooks::github::{self, Account, Api, ApiError, Cursor, Repository, Stream};
use tokio::sync::RwLock;

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "snake_case")]
pub(super) enum Mode {
    #[default]
    Poll,
    Webhook,
    Both,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Options {
    /// Explicit identity even when the instance has no GitHub inbox.
    #[serde(default)]
    pub identity: bool,
    #[serde(default)]
    pub(super) login: String,
    mode: Mode,
    seconds: u64,
    #[serde(default)]
    pub verified: Option<Verified>,
}
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Verified {
    pub account: Account,
    pub repositories: BTreeMap<String, Repository>,
    members: BTreeMap<String, Account>,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            identity: false,
            login: String::new(),
            mode: Mode::Poll,
            seconds: 60,
            verified: None,
        }
    }
}
pub(super) fn gh_path() -> PathBuf {
    #[cfg(target_os = "macos")]
    for path in ["/opt/homebrew/bin/gh", "/usr/local/bin/gh"] {
        if Path::new(path).is_file() {
            return path.into();
        }
    }
    PathBuf::from("gh")
}
fn vault() -> Result<CredentialVault> {
    let root = super::owner::root()?;
    Ok(CredentialVault::new(
        root.join("github.key"),
        root.join("github.vault"),
    ))
}
fn login_key(name: &str) -> String {
    name.trim().trim_start_matches('@').to_ascii_lowercase()
}
// Never inherit a shell token or a wrapper's config directory. Both discovery
// and credential lookup run as the user of the selected device.
async fn gh(args: &[&str]) -> Result<Vec<u8>> {
    let mut cmd = create_tokio_command(gh_path());
    cmd.args(args)
        .env_remove("GH_TOKEN")
        .env_remove("GITHUB_TOKEN")
        .env_remove("GH_CONFIG_DIR")
        .env("GH_PROMPT_DISABLED", "1")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(15), cmd.output())
        .await
        .context("GitHub CLI timed out on the target device")?
        .context("Install GitHub CLI on the target device")?;
    ensure!(
        out.status.success(),
        "Cannot read GitHub CLI accounts. Check gh auth status on the target device"
    );
    Ok(out.stdout)
}

fn valid_login(login: &str) -> bool {
    !login.is_empty()
        && login
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-')
}

fn verify_selection(login: &str, account: &Account, prior: Option<&Account>) -> Result<()> {
    ensure!(
        login.eq_ignore_ascii_case(&account.login),
        "unexpected GitHub CLI account"
    );
    // A new selection is explicit. A reused username cannot inherit an old grant.
    if let Some(saved) = prior.filter(|saved| saved.login.eq_ignore_ascii_case(login)) {
        ensure!(
            saved.id == account.id,
            "The selected GitHub login now belongs to a different account"
        );
    }
    Ok(())
}

async fn cli_token(login: &str) -> Result<String> {
    ensure!(valid_login(login), "Select a signed-in GitHub account");
    let bytes = gh(&["auth", "token", "--hostname", "github.com", "--user", login]).await?;
    let token = String::from_utf8(bytes).map_err(|_| anyhow!("Invalid GitHub CLI output"))?;
    ensure!(!token.trim().is_empty(), "GitHub CLI account unavailable");
    Ok(token.trim().into())
}

#[derive(Deserialize)]
struct Status {
    hosts: BTreeMap<String, Vec<CliAccount>>,
}
#[derive(Deserialize, Serialize)]
struct CliAccount {
    login: String,
    active: bool,
    #[serde(skip_serializing)]
    state: String,
}

impl Status {
    fn choices(mut self, requested: &str, pinned: Option<&Account>) -> Value {
        let mut accounts = self.hosts.remove("github.com").unwrap_or_default();
        let logged_out = accounts.is_empty();
        accounts.retain(|a| a.state == "success" && valid_login(&a.login));
        accounts.sort_by_key(|a| (!a.active, login_key(&a.login)));
        let login = if requested.is_empty() {
            pinned.map_or("", |a| &a.login)
        } else {
            requested
        };
        // A lost selection must never turn into permission to use another account.
        let selected = if login.is_empty() {
            accounts.iter().find(|a| a.active || accounts.len() == 1)
        } else {
            accounts
                .iter()
                .find(|a| a.login.eq_ignore_ascii_case(login))
        };
        let status = if selected.is_some() {
            "ready"
        } else if !login.is_empty() {
            "missing"
        } else if logged_out {
            "signed_out"
        } else if accounts.is_empty() {
            "invalid"
        } else {
            "choose"
        };
        json!({
            "accounts": accounts,
            "selected": selected.map_or(login, |a| &a.login),
            "status": status,
        })
    }
}

pub(super) async fn accounts(requested: &str, pinned: Option<&Account>) -> Result<Value> {
    let bytes = gh(&[
        "auth",
        "status",
        "--hostname",
        "github.com",
        "--json",
        "hosts",
    ])
    .await?;
    let status: Status = serde_json::from_slice(&bytes)
        .context("Cannot read GitHub CLI status. Update gh on the target device")?;
    Ok(status.choices(requested, pinned))
}

impl Options {
    async fn webhook_secret(&self, instance: &str, input: &str) -> Result<String> {
        if !input.trim().is_empty() {
            return Ok(input.trim().to_owned());
        }
        Ok(String::from_utf8(
            vault()?
                .get(&format!("{instance}/webhook"))
                .await?
                .context("GitHub webhook secret required")?,
        )?)
    }
    pub(super) async fn save_webhook_secret(&self, instance: &str, input: &str) -> Result<()> {
        let vault = vault()?;
        let entry = format!("{instance}/webhook");
        if self.verified.is_none() || self.mode == Mode::Poll {
            if vault.get(&entry).await?.is_some() {
                vault.remove(&entry).await?;
            }
        } else if !input.trim().is_empty() {
            vault.set(&entry, input.trim().as_bytes()).await?;
        }
        Ok(())
    }
    pub(super) async fn resolve(
        &mut self,
        instance: &str,
        rules: &mut [Binding],
        previous: &Options,
        webhook_secret: &str,
    ) -> Result<()> {
        self.verified = None;
        if !rules.iter().any(|r| r.connection == "github") {
            if !self.identity {
                return Ok(());
            }
            // With only an identity, never require a callback secret or open a port.
            self.mode = Mode::Poll;
            self.seconds = self.seconds.clamp(60, 3600);
        }
        ensure!(
            self.mode == Mode::Webhook || (60..=3600).contains(&self.seconds),
            "poll interval must be 60–3600 seconds"
        );
        if self.mode != Mode::Poll {
            self.webhook_secret(instance, webhook_secret).await?;
        }
        let api = Api::new(cli_token(&self.login).await?)?;
        let account = api.account().await?;
        let old = previous.verified.as_ref();
        verify_selection(&self.login, &account, old.map(|p| &p.account))?;
        if rules.iter().any(|r| r.connection == "github" && r.enabled) {
            self.identity = true;
        }
        let mut pinned = Verified {
            account,
            repositories: BTreeMap::new(),
            members: BTreeMap::new(),
        };
        for rule in rules.iter_mut().filter(|r| r.connection == "github") {
            let path = rule
                .path
                .first_mut()
                .context("GitHub repository required")?;
            let key = github::repository_name(path)?.to_ascii_lowercase();
            if !pinned.repositories.contains_key(&key) {
                let repo = api.repository(path).await?;
                ensure!(
                    old.and_then(|p| p.repositories.get(&key))
                        .is_none_or(|prior| prior.id == repo.id),
                    "repository identity changed, remove the old binding first"
                );
                pinned.repositories.insert(key.clone(), repo);
            }
            *path = pinned.repositories[&key].full_name.clone();
            for actor in &mut rule.actors {
                let key = login_key(actor);
                if !pinned.members.contains_key(&key) {
                    let user = api.user(&key).await?;
                    ensure!(
                        user.id != pinned.account.id,
                        "the agent cannot trigger itself"
                    );
                    ensure!(
                        old.and_then(|p| p.members.get(&key))
                            .is_none_or(|prior| prior.id == user.id),
                        "GitHub member identity changed, revoke the old grant first"
                    );
                    pinned.members.insert(key.clone(), user);
                }
                *actor = pinned.members[&key].login.clone();
            }
        }
        self.login = pinned.account.login.clone();
        self.verified = Some(pinned);
        Ok(())
    }
    pub(super) fn member(&self, login: &str) -> Result<String> {
        let user = self
            .verified
            .as_ref()
            .and_then(|p| p.members.get(&login_key(login)))
            .context("GitHub member must belong to a verified binding")?;
        Ok(user.id.to_string())
    }
    pub(super) fn materialize(&self, rule: &mut Binding) -> Result<()> {
        let path = rule.path.first_mut().context("repository required")?;
        let repo = self
            .verified
            .as_ref()
            .and_then(|p| p.repositories.get(&path.to_ascii_lowercase()))
            .context("unverified GitHub repository")?;
        *path = repo.id.to_string();
        for actor in &mut rule.actors {
            *actor = self.member(actor)?;
        }
        Ok(())
    }
    pub(super) async fn attach(
        &self,
        cfg: &Config,
        hooks: &mut Hooks,
    ) -> Result<Option<Arc<Connection>>> {
        let Some(pin) = &self.verified else {
            return Ok(None);
        };
        let enabled: Vec<_> = cfg
            .bindings
            .iter()
            .filter(|r| r.connection == "github" && r.enabled)
            .collect();
        if enabled.is_empty() && !self.identity {
            return Ok(None);
        }
        let token = cli_token(&pin.account.login).await?;
        let api = Api::new(token.clone())?;
        // Restoring a polling profile must not block local sessions on GitHub.
        // Use the saved grants, then verify the CLI identity at each network boundary.
        let account = &pin.account;
        let webhook = !enabled.is_empty() && self.mode != Mode::Poll;
        // Non-Unix Workers receive a snapshot of the CLI token without the
        // per-call POSIX account guard. Check it before exposing it to a turn.
        if webhook || cfg!(not(unix)) {
            ensure!(
                api.account().await?.id == account.id,
                "GitHub CLI identity changed"
            );
        }
        if webhook {
            hooks.github = Some(Arc::new(github::Github::new(
                "github".into(),
                self.webhook_secret(&cfg.instance, "").await?,
                account.login.clone(),
                account.id,
            )?));
        }
        Ok(Some(self.connect(pin, &enabled, hooks, api, token)))
    }

    fn connect(
        &self,
        pin: &Verified,
        enabled: &[&Binding],
        hooks: &mut Hooks,
        api: Api,
        token: String,
    ) -> Arc<Connection> {
        let account = pin.account.clone();
        let repos = pin
            .repositories
            .values()
            .filter(|r| enabled.iter().any(|b| b.path[0] == r.id.to_string()))
            .cloned()
            .collect();
        hooks
            .identities
            .push(("github".into(), account.id.to_string()));
        let connection = Arc::new(Connection {
            api,
            account,
            repos,
            token,
            interval: self.seconds.clamp(60, 3600),
            polling: !enabled.is_empty() && self.mode != Mode::Webhook,
            health: RwLock::new(
                json!({"state":if enabled.is_empty(){"identity"}else if self.mode==Mode::Webhook{"webhook"}else{"starting"}}),
            ),
        });
        if enabled.iter().any(|r| r.reply) {
            hooks.senders.push(("github", connection.clone()));
        }
        connection
    }
}

pub(super) struct Connection {
    pub api: Api,
    pub account: Account,
    pub repos: Vec<Repository>,
    pub token: String,
    interval: u64,
    pub polling: bool,
    pub health: RwLock<Value>,
}
#[async_trait]
impl webhooks::Transport for Connection {
    async fn post(&self, reply: &threadport::Reply) -> threadport::Outcome {
        use threadport::{Outcome, Sender};
        match self.api.account().await {
            Ok(account) if account.id == self.account.id => {
                self.api.sender("github").send(reply).await
            }
            Ok(_) => Outcome::Rejected,
            Err(_) => Outcome::Retryable,
        }
    }
}

impl Connection {
    // Inbox subscriptions never grant access to a new source. Worker delivery
    // can use other repositories authorized by this instance's pinned account.
    pub(super) async fn worker_repository(&self, slug: &str) -> Result<Repository> {
        let repo = self.api.repository(slug).await?;
        ensure!(
            self.repos
                .iter()
                .filter(|r| r.full_name.eq_ignore_ascii_case(slug))
                .all(|pin| pin.id == repo.id)
                && self.api.account().await?.id == self.account.id,
            "GitHub identity changed"
        );
        Ok(repo)
    }
    pub(super) async fn repository(&self, slug: &str) -> Result<Repository> {
        ensure!(
            self.repos
                .iter()
                .any(|r| r.full_name.eq_ignore_ascii_case(slug)),
            "origin does not match an enabled GitHub binding"
        );
        self.worker_repository(slug).await
    }
    fn scope(&self, repo: &Repository, stream: Stream) -> String {
        format!("{}/{}/{}", self.account.id, repo.id, stream.path())
    }
    // Record all starting points before the first network operation. A rate limit
    // on the first stream followed by a restart must not drop the others.
    async fn initialize(&self, q: &Queue, start: i64) -> Result<()> {
        let mut cursors = Vec::new();
        for repo in &self.repos {
            for stream in Stream::ALL {
                let cursor = Cursor::new(repo, &self.account, stream, start);
                cursors.push((self.scope(repo, stream), serde_json::to_string(&cursor)?));
            }
        }
        q.run(move |b| {
            let tx = b.journal.transaction()?;
            for (key, initial) in cursors {
                tx.execute(
                    "INSERT OR IGNORE INTO github_cursors(scope,cursor) VALUES(?,?)",
                    params![key, initial],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
        .await
    }
    async fn stream(&self, q: &Queue, repo: &Repository, stream: Stream) -> Result<u64> {
        let key = self.scope(repo, stream);
        let (cursor, key) = q
            .run(move |b| {
                let saved: String = b.journal.query_row(
                    "SELECT cursor FROM github_cursors WHERE scope=?",
                    [&key],
                    |r| r.get(0),
                )?;
                Ok((serde_json::from_str::<Cursor>(&saved)?, key))
            })
            .await?;
        let batch = self
            .api
            .poll("github", &self.account, repo, &cursor)
            .await?;
        for event in batch.events {
            q.ingest(event).await?;
        }
        q.run(move |b| {
            b.journal.execute(
                "UPDATE github_cursors SET cursor=? WHERE scope=?",
                params![serde_json::to_string(&batch.next)?, key],
            )?;
            Ok(())
        })
        .await?;
        Ok(batch.minimum_interval)
    }
    // A verified delivery is enough to watch that PR. It never becomes
    // an inbox repository or authorizes reading arbitrary discussions.
    async fn delivery_repositories(&self, q: &Queue) -> Result<Vec<(u64, String)>> {
        let mut rows = q
            .run(|b| {
                let mut stmt = b.journal.prepare(
                    "SELECT DISTINCT d.repository,d.slug FROM active_deliveries d
                     LEFT JOIN pull_watches w ON d.repository=w.repository AND d.number=w.number
                     WHERE d.number IS NOT NULL AND
                       (COALESCE(json_extract(w.checkpoint,'$.finished'),0)=0
                        OR json_extract(w.checkpoint,'$.pending') IS NOT NULL)",
                )?;
                let rows =
                    stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
                let mut repos = Vec::new();
                for row in rows {
                    let (id, slug) = row?;
                    repos.push((id.parse::<u64>()?, slug));
                }
                Ok(repos)
            })
            .await?;
        rows.retain(|(id, _)| !self.repos.iter().any(|r| r.id == *id));
        Ok(rows)
    }
    async fn round(&self, q: &Queue, host: &InstanceHost) -> Result<(u64, Option<String>)> {
        let deliveries = self.delivery_repositories(q).await?;
        if self.repos.is_empty() && deliveries.is_empty() {
            // An idle identity is not a reason to poll GitHub.
            return Ok((self.interval, None));
        }
        ensure!(
            self.api.account().await?.id == self.account.id,
            "GitHub CLI identity changed"
        );
        let mut delay = self.interval;
        let mut failure = None;
        let mut watch_error = None;
        for repo in &self.repos {
            if let Err(err) = activity::sync(self, q, host, repo).await {
                if matches!(err.downcast_ref::<ApiError>(), Some(ApiError::Limited(_))) {
                    return Err(err);
                }
                // A missing Checks permission on one PR must not slow down
                // all issue intake. Rate limits still apply to the account.
                watch_error = Some(format!("{} PR activity: {err:#}", repo.full_name));
            }
            if !self.polling {
                continue;
            }
            for stream in Stream::ALL {
                match self.stream(q, repo, stream).await {
                    Ok(seconds) => delay = delay.max(seconds),
                    Err(err)
                        if matches!(err.downcast_ref::<ApiError>(), Some(ApiError::Limited(_))) =>
                    {
                        return Err(err)
                    }
                    Err(err) => {
                        failure = Some(err.context(format!("{} {}", repo.full_name, stream.path())))
                    }
                }
            }
        }
        for (id, slug) in deliveries {
            let result: Result<()> = async {
                let repo = self.api.repository(&slug).await?;
                ensure!(repo.id == id, "PR repository identity changed");
                activity::sync(self, q, host, &repo).await
            }
            .await;
            if let Err(err) = result {
                if matches!(err.downcast_ref::<ApiError>(), Some(ApiError::Limited(_))) {
                    return Err(err);
                }
                watch_error = Some(format!("{slug} PR activity: {err:#}"));
            }
        }
        if let Some(err) = failure {
            return Err(err);
        }
        Ok((delay, watch_error))
    }
    pub(super) async fn run(
        self: Arc<Self>,
        q: Queue,
        host: InstanceHost,
        stop: CancellationToken,
    ) -> Result<()> {
        if self.polling {
            self.initialize(&q, store::now()).await?;
        }
        let mut failures = 0u32;
        let mut success = None;
        loop {
            let result =
                tokio::select! {_=stop.cancelled()=>return Ok(()),r=self.round(&q,&host)=>r};
            let (delay, error) = match result {
                Ok((delay, watch_error)) => {
                    if watch_error.is_none() {
                        success = Some(store::now());
                    }
                    failures = 0;
                    (delay, watch_error)
                }
                Err(e) => {
                    failures = failures.saturating_add(1);
                    let wait = match e.downcast_ref::<ApiError>() {
                        Some(ApiError::Limited(t)) => *t,
                        _ => self.interval.saturating_mul(1 << failures.min(5)).min(3600),
                    };
                    (wait.max(self.interval), Some(format!("{e:#}")))
                }
            };
            let state = if error.is_some() {
                "error"
            } else if self.repos.is_empty() {
                "identity"
            } else if self.polling {
                "ready"
            } else {
                "webhook"
            };
            *self.health.write().await = json!({
                "state":state, "error":error, "last_success":success,
                "next":store::now().saturating_add(delay as i64)
            });
            tokio::select! {_=stop.cancelled()=>return Ok(()),_=tokio::time::sleep(Duration::from_secs(delay))=>{}}
        }
    }
}

#[cfg(test)]
fn offline_connection(
    options: &Options,
    cfg: &Config,
    hooks: &mut Hooks,
) -> Result<Arc<Connection>> {
    let enabled = cfg
        .bindings
        .iter()
        .filter(|r| r.connection == "github" && r.enabled)
        .collect::<Vec<_>>();
    let token = "offline-fixture".to_owned();
    Ok(options.connect(
        options.verified.as_ref().unwrap(),
        &enabled,
        hooks,
        Api::new(token.clone())?,
        token,
    ))
}

#[cfg(test)]
pub(super) async fn exercise_credentials() -> Result<()> {
    let mut options: Options =
        serde_json::from_value(json!({"mode":"both","login":"bot","seconds":60,
      "verified":{"account":{"login":"bot","id":999},"repositories":{},"members":{}}}))?;
    options
        .save_webhook_secret("sample", "fixture-webhook")
        .await?;
    assert_eq!(
        options.webhook_secret("sample", "").await?,
        "fixture-webhook"
    );
    assert!(options.webhook_secret("other", "").await.is_err());
    let bytes = tokio::fs::read(super::owner::root()?.join("github.vault")).await?;
    assert!(!String::from_utf8_lossy(&bytes).contains("fixture-webhook"));
    assert!(!serde_json::to_string(&options)?.contains("fixture-webhook"));
    options.mode = Mode::Poll;
    options.save_webhook_secret("sample", "").await?;
    assert!(vault()?.get("sample/webhook").await?.is_none());
    let dir = tempfile::tempdir()?;
    let mut cfg = crate::tests::config(&dir)?;
    cfg.instance = "sample".into();
    cfg.bindings.retain(|b| b.connection == "feishu");
    let mut hooks = Hooks::configured(&[])?;
    assert!(options.attach(&cfg, &mut hooks).await?.is_none());
    options.identity = true;
    let conn = offline_connection(&options, &cfg, &mut hooks)?;
    assert!(conn.repos.is_empty() && !conn.polling);
    assert!(hooks.github.is_none() && hooks.senders.is_empty());
    assert_eq!(hooks.identities, [("github".to_owned(), "999".to_owned())]);
    let queue = Queue::open(dir.path(), "sample")?;
    queue.run(|b| {
        b.journal.execute("INSERT INTO deliveries VALUES(1,1,'worker/42/9/hash','42','fixture/sample','topic','hash',9,'url')",[])?;
        Ok(())
    }).await?;
    assert_eq!(
        conn.delivery_repositories(&queue).await?,
        [(42, "fixture/sample".to_owned())]
    );
    queue
        .run(|b| {
            b.journal.execute(
                "INSERT INTO pull_watches VALUES('42',9,?)",
                [json!({"finished":true}).to_string()],
            )?;
            Ok(())
        })
        .await?;
    assert!(conn.delivery_repositories(&queue).await?.is_empty());
    assert!(conn.repository("fixture/sample").await.is_err());
    options.identity = false;
    let previous = options.clone();
    options
        .resolve("sample", &mut [], &previous, Default::default())
        .await?;
    assert!(options.verified.is_none());
    options.save_webhook_secret("sample", "").await?;
    Ok(())
}

#[cfg(test)]
pub(super) async fn exercise_intake(options: &Options, cfg: &Config, q: &Queue) -> Result<()> {
    let mut hooks = Hooks::configured(&[])?;
    let conn = offline_connection(options, cfg, &mut hooks)?;
    assert!(hooks.github.is_none() && conn.polling);
    conn.initialize(q, 100).await?;
    conn.initialize(q, 200).await?;
    q.run(|b| {
        let count: i64 = b.journal.query_row(
            "SELECT count(*) FROM github_cursors WHERE json_extract(cursor,'$.start')=100",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(count, 3);
        Ok(())
    })
    .await
}

#[async_trait]
impl store::SourceReader for Connection {
    fn connection(&self) -> &str {
        "github"
    }
    async fn read(
        &self,
        event: &threadport::Event,
        page: Option<u32>,
    ) -> Result<threadport::ThreadPage> {
        use threadport::ThreadReader;
        let id = event
            .path
            .first()
            .context("missing repository")?
            .parse::<u64>()?;
        let pin = self
            .repos
            .iter()
            .find(|r| r.id == id)
            .context("repository binding unavailable")?;
        let repo = self.repository(&pin.full_name).await?;
        Ok(self
            .api
            .conversation(&repo)
            .read_thread(event, page)
            .await?)
    }
}

#[cfg(test)]
mod account_tests {
    use super::*;

    fn list(rows: Value, requested: &str, pinned: Option<&Account>) -> Value {
        serde_json::from_value::<Status>(json!({"hosts":{"github.com":rows}}))
            .unwrap()
            .choices(requested, pinned)
    }

    #[test]
    fn only_usable_logins_are_offered_and_active_is_the_default() {
        let bot = json!({"login":"bot","active":false,"state":"success","token":"sensitive","tokenSource":"keyring"});
        let active = json!({"login":"alice","active":true,"state":"success"});
        let expired = json!({"login":"lost","active":true,"state":"error"});
        assert_eq!(list(json!([]), "", None)["status"], "signed_out");
        assert_eq!(list(json!([expired]), "", None)["status"], "invalid");
        let only = list(json!([bot]), "", None);
        assert_eq!(
            only,
            json!({"accounts":[{"login":"bot","active":false}],
            "selected":"bot","status":"ready"})
        );
        let both = json!([bot, active, expired]);
        let defaults = list(both.clone(), "", None);
        assert_eq!(defaults["selected"], "alice");
        assert_eq!(defaults["accounts"].as_array().unwrap().len(), 2);
        assert_eq!(list(both, "BOT", None)["selected"], "bot");
    }

    #[test]
    fn replacement_requires_a_matching_selection_and_rejects_reused_names() {
        let saved = Account {
            id: 7,
            login: "bot".into(),
        };
        let replacement = Account {
            id: 9,
            login: "new-bot".into(),
        };
        let recycled = Account {
            id: 9,
            login: "Bot".into(),
        };
        assert!(verify_selection("new-bot", &replacement, Some(&saved)).is_ok());
        assert!(verify_selection("bot", &replacement, Some(&saved)).is_err());
        assert!(verify_selection("Bot", &recycled, Some(&saved)).is_err());
        assert!(verify_selection("BOT", &saved, Some(&saved)).is_ok());
    }

    #[test]
    fn explicit_choice_overrides_saved_login_but_active_account_does_not() {
        let bot = Account {
            id: 999,
            login: "bot".into(),
        };
        let active = json!({"login":"alice","active":true,"state":"success"});
        let other = json!({"login":"bot","active":false,"state":"success"});
        let both = json!([active, other]);
        assert_eq!(list(both.clone(), "", Some(&bot))["selected"], "bot");
        assert_eq!(list(both, "alice", Some(&bot))["selected"], "alice");
        assert_eq!(
            list(json!([active]), "alice", Some(&bot))["status"],
            "ready"
        );
        for pin in [Some(&bot), None] {
            let lost = list(json!([active]), "bot", pin);
            assert_eq!(lost["selected"], "bot");
            assert_eq!(lost["status"], "missing");
        }
    }
}
