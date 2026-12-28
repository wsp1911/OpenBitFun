//! Verify Worker-reported PRs against GitHub and the assignment. Manual
//! publication from a reviewed diff uses the same durable delivery journal.
use super::*;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use engine::{Command, Phase};
use github::Connection;
use openbitfun_core::service::git::{execute_git_readonly_command as git, snapshot_worktree};
use openbitfun_services_core::process_manager::create_tokio_command;
use rusqlite::params;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use threadport_webhooks::github::{Account, Repository};

pub(super) fn github_slug(remote: &str) -> Option<&str> {
    let path = [
        "https://github.com/",
        "git@github.com:",
        "ssh://git@github.com/",
    ]
    .iter()
    .find_map(|prefix| remote.strip_prefix(prefix))?;
    let slug = path.strip_suffix(".git").unwrap_or(path);
    let (owner, repo) = slug.split_once('/')?;
    [owner, repo]
        .iter()
        .all(|s| {
            !s.is_empty()
                && !s.starts_with(['.', '-'])
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        })
        .then_some(slug)
}
struct Review {
    path: String,
    base: String,
    tree: String,
    patch: String,
    remote: String,
    branch: String,
    worker_branch: String,
    digest: String,
    revision: u64,
    eligible: bool,
    worker_delivery: bool,
}
fn allowed(
    host: &InstanceHost,
    ticket: u64,
    revision: u64,
    worker: Option<&engine::Run>,
) -> Result<bool> {
    let s = host.snapshot()?;
    Ok(!s.policy.paused
        && s.tickets.iter().any(|t| {
            t.assignment.ticket == ticket
                && t.revision == revision
                && match worker {
                    None => {
                        t.phase == Phase::Ready
                            && !s.running.iter().any(|r| r.assignment.ticket == ticket)
                    }
                    Some(run) => {
                        t.phase == Phase::Running
                            && run.assignment == t.assignment
                            && s.running.contains(run)
                    }
                }
                && s.policy.grant(&t.assignment.project).is_some()
        }))
}
async fn review(host: &InstanceHost, ticket: u64) -> Result<Review> {
    let t = host
        .snapshot()?
        .tickets
        .into_iter()
        .find(|t| t.assignment.ticket == ticket)
        .context("unknown ticket")?;
    let (res, path) = host.verified_workspace(&t.assignment).await?;
    let legacy = res.baseline.is_some();
    let (path, base) = if let Some(base) = res.baseline {
        (path, base)
    } else {
        let paths = host.workspace_repositories(&t.assignment).await?;
        let [path] = paths.as_slice() else {
            anyhow::bail!("select a repository in the workspace Git panel")
        };
        let dir = path.to_str().context("invalid checkout")?;
        // Display-only. Never initialize a repository or invent a publication base.
        let base = match git(dir, &["merge-base", "HEAD", "refs/remotes/origin/HEAD"]).await {
            Ok(base) => base,
            Err(_) => git(dir, &["rev-parse", "HEAD"]).await?,
        }
        .trim()
        .to_owned();
        (path.clone(), base)
    };
    let path = path.to_str().context("invalid checkout")?.to_owned();
    let dir = tempfile::tempdir()?;
    let index = dir.path().join("index");
    let (tree, patch) = snapshot_worktree(&path, &base, index.to_str().context("index")?).await?;
    ensure!(
        patch.len() <= 512 * 1024,
        "diff exceeds 512 KiB, inspect the worktree locally"
    );
    let remote = git(&path, &["remote", "get-url", "--push", "--all", "origin"])
        .await
        .unwrap_or_default()
        .trim()
        .to_owned();
    let revision = t.revision;
    let branch = if legacy {
        format!("superagent/{}/{ticket}-{revision}", host.main_session())
    } else {
        git(&path, &["branch", "--show-current"])
            .await?
            .trim()
            .to_owned()
    };
    // Keep an immutable digest for manual diff review. A linked Worker
    // branch blocks a second publication even after the ticket advances.
    let digest = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&(
            host.main_session(),
            &base,
            &tree,
            &remote,
            &t.assignment
        ))?)
    );
    let eligible = legacy
        && !patch.is_empty()
        && !patch.contains("GIT binary patch")
        && !patch.contains('\u{fffd}')
        && github_slug(&remote).is_some()
        && allowed(host, ticket, revision, None)?;
    Ok(Review {
        path,
        base,
        tree,
        patch,
        remote,
        branch,
        worker_branch: worker_shell::branch(host, &t.assignment),
        digest,
        revision,
        eligible,
        worker_delivery: !legacy,
    })
}

async fn recorded(queue: &Queue, ticket: u64, review: &Review) -> Result<bool> {
    let revision = review.revision;
    let digest = review.digest.clone();
    let worker_branch = review.worker_branch.clone();
    queue
        .run(move |b| {
            Ok(b.journal.query_row(
                "SELECT EXISTS(SELECT 1 FROM deliveries WHERE ticket=? AND (revision=? OR digest=? OR (number IS NOT NULL AND branch=?)))",
                params![ticket, revision,digest,worker_branch],
                |row| row.get(0),
            )?)
        })
        .await
}

pub(super) async fn preview(host: &InstanceHost, queue: &Queue, ticket: u64) -> Result<Value> {
    let r = review(host, ticket).await?;
    let can_publish = r.eligible && !recorded(queue, ticket, &r).await?;
    Ok(
        json!({"ticket":ticket,"revision":r.revision,"digest":r.digest,"base":r.base,
        "patch":r.patch,"repository":github_slug(&r.remote),"branch":r.branch,"worker_delivery":r.worker_delivery,"can_publish":can_publish}),
    )
}

pub(super) fn verify_worker_pull(
    pr: &Value,
    number: u64,
    repo: &Repository,
    bot: &Account,
    branch: &str,
    sha: &str,
) -> Result<()> {
    ensure!(
        number > 0
            && pr["number"] == number
            && pr["state"] == "open"
            && pr["user"]["id"] == bot.id
            && pr["head"]["ref"] == branch
            && pr["head"]["sha"] == sha
            && pr["head"]["repo"]["id"] == repo.id
            && pr["base"]["repo"]["id"] == repo.id,
        "PR must be open and match the bot, repository, current branch and local HEAD"
    );
    Ok(())
}

// A registered session root is stable. A Worker may have cloned its
// repository anywhere under it, or may not need a checkout at all.
pub(super) async fn checkout(
    host: &InstanceHost,
    a: &engine::Assignment,
    repo: &Repository,
    branch: &str,
) -> Result<Option<PathBuf>> {
    ensure!(
        worker_shell::repository_id(a) == Some(repo.id),
        "unbound GitHub repository"
    );
    let mut found = None;
    for path in host.workspace_repositories(a).await? {
        let Some(dir) = path.to_str() else { continue };
        if !path.join(".git").is_dir()
            || git(dir, &["branch", "--show-current"])
                .await
                .unwrap_or_default()
                .trim()
                != branch
        {
            continue;
        }
        let matches = |remote: &str| {
            github_slug(remote.trim()).is_some_and(|s| s.eq_ignore_ascii_case(&repo.full_name))
        };
        if !matches(
            &git(dir, &["remote", "get-url", "--all", "origin"])
                .await
                .unwrap_or_default(),
        ) || !matches(
            &git(dir, &["remote", "get-url", "--push", "--all", "origin"])
                .await
                .unwrap_or_default(),
        ) {
            continue;
        }
        ensure!(
            found.is_none(),
            "multiple checkouts match the assignment branch"
        );
        found = Some(path);
    }
    Ok(found)
}

// The optional model-supplied slug only narrows the search. Never construct
// a path or choose a network destination from a report.
async fn select_checkout(
    paths: Vec<PathBuf>,
    repository: Option<&str>,
) -> Result<(String, String)> {
    let mut found = None;
    for path in paths {
        let Some(dir) = path.to_str() else { continue };
        let Some(slug) = worker_shell::checkout_slug(dir).await else {
            continue;
        };
        if repository.is_some_and(|name| !name.eq_ignore_ascii_case(&slug)) {
            continue;
        }
        ensure!(
            found.is_none(),
            "ambiguous GitHub checkouts, provide a unique pr_repository"
        );
        found = Some((dir.to_owned(), slug));
    }
    found.context("no matching GitHub checkout with consistent fetch and push origins")
}

pub(super) async fn link_worker_pr(
    host: &InstanceHost,
    queue: &Queue,
    gh: &dyn Platform,
    run: &engine::Run,
    binding: &openbitfun_core::superagent::WorkerGitHub,
    number: u64,
    repository: Option<&str>,
) -> Result<String> {
    let ticket = run.assignment.ticket;
    let revision = host
        .snapshot()?
        .tickets
        .into_iter()
        .find(|t| t.assignment == run.assignment)
        .context("unknown assignment")?
        .revision;
    ensure!(
        allowed(host, ticket, revision, Some(run))?,
        "inactive assignment"
    );
    let (res, path) = host.verified_workspace(&run.assignment).await?;
    ensure!(res.session == run.session, "worker session changed");
    let candidates = if res.baseline.is_some() {
        vec![path]
    } else {
        host.workspace_repositories(&run.assignment).await?
    };
    let (path, slug) = select_checkout(candidates, repository).await?;
    let sha = git(&path, &["rev-parse", "HEAD"]).await?.trim().to_owned();
    let branch = git(&path, &["branch", "--show-current"])
        .await?
        .trim()
        .to_owned();
    ensure!(
        res.baseline.as_deref() != Some(sha.as_str()) && !branch.is_empty(),
        "commit on a local branch before reporting a PR"
    );
    let (repo, bot) = gh.target(&slug, &sha).await?;
    ensure!(
        bot.login.eq_ignore_ascii_case(&binding.account)
            && bot.id == gh.bot().account.id
            && repo.full_name.eq_ignore_ascii_case(&slug)
            && repo.push,
        "GitHub account or repository changed"
    );
    let pr = gh
        .pulls(&repo, &branch)
        .await?
        .into_iter()
        .find(|pr| pr["number"] == number)
        .context("PR not found on the current branch")?;
    verify_worker_pull(&pr, number, &repo, &bot, &branch, &sha)?;
    ensure!(
        allowed(host, ticket, revision, Some(run))?
            && git(&path, &["rev-parse", "HEAD"]).await?.trim() == sha,
        "assignment or HEAD changed during PR verification"
    );
    ensure!(
        git(&path, &["branch", "--show-current"]).await?.trim() == branch
            && worker_shell::checkout_slug(&path).await.as_deref() == Some(slug.as_str()),
        "branch or origin changed during PR verification"
    );
    record_worker_pr(
        host,
        queue,
        &run.assignment,
        revision,
        VerifiedPull {
            repo,
            branch,
            sha,
            number,
        },
        false,
    )
    .await
}

pub(super) struct VerifiedPull {
    pub repo: Repository,
    pub branch: String,
    pub sha: String,
    pub number: u64,
}
pub(super) async fn record_worker_pr(
    host: &InstanceHost,
    queue: &Queue,
    assignment: &engine::Assignment,
    revision: u64,
    pull: VerifiedPull,
    recovered: bool,
) -> Result<String> {
    let (ticket, generation) = (assignment.ticket, assignment.generation);
    let VerifiedPull {
        repo,
        branch,
        sha,
        number,
    } = pull;
    let url = format!("https://github.com/{}/pull/{number}", repo.full_name);
    let repo_id = repo.id.to_string();
    let thread = queue.github_thread(repo_id.clone(), number).await?;
    let kind = if recovered { "recovered" } else { "worker" };
    let digest = format!("{kind}/{repo_id}/{number}/{sha}");
    let receipt = url.clone();
    // Reserve the PR for this ticket before linking the thread. Repeating a
    // verified report repairs an interrupted link or records an updated head.
    queue
        .run(move |b| {
            let tx = b.journal.transaction()?;
            let n = tx.execute(
                "INSERT INTO deliveries(ticket,revision,digest,repository,slug,branch,sha,number,url)
                 VALUES(?,?,?,?,?,?,?,?,?)
                 ON CONFLICT(repository,number) DO UPDATE SET sha=excluded.sha,digest=excluded.digest
                 WHERE ticket=excluded.ticket AND branch=excluded.branch
                 AND NOT EXISTS (SELECT 1 FROM archived_deliveries a
                    WHERE a.ticket=deliveries.ticket AND a.revision=deliveries.revision)",
                params![ticket, revision, digest, repo_id, repo.full_name, branch, sha, number, receipt],
            )?;
            ensure!(n == 1, "PR already belongs to another assignment");
            // Replace the suggested branch with the actual, verified checkout.
            // Preserve the original watch start when upgrading an existing hint.
            tx.execute(
                "INSERT INTO worker_branches(ticket,generation,slug,branch,started) VALUES(?,?,?,?,?)
                 ON CONFLICT(ticket,generation) DO UPDATE SET slug=excluded.slug,branch=excluded.branch",
                params![ticket, generation, repo.full_name, branch, store::now()],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await?;
    host.submit(
        &format!("worker-pr/{ticket}/{thread}"),
        Command::Link { ticket, thread },
    )?;
    Ok(url)
}

pub(super) struct Intent {
    repo: String,
    slug: String,
    branch: String,
    sha: String,
}
pub(super) async fn publish(
    host: &InstanceHost,
    queue: &Queue,
    ticket: u64,
    revision: u64,
    digest: &str,
    connection: Option<&Connection>,
) -> Result<()> {
    let Some(connection) = connection else {
        anyhow::bail!("GitHub connection required")
    };
    publish_to(connection, host, queue, ticket, revision, digest).await
}

#[async_trait]
pub(super) trait Platform: Send + Sync {
    fn bot(&self) -> worker_shell::Bot<'_>;
    fn repositories(&self) -> &[Repository];
    async fn pulls(&self, repo: &Repository, branch: &str) -> Result<Vec<Value>>;
    async fn target(&self, slug: &str, sha: &str) -> Result<(Repository, Account)>;
    async fn draft(&self, repo: &Repository, head: &str, title: &str) -> Result<Value>;
    async fn push(&self, path: &str, remote: &str, i: &Intent) -> Result<()>;
}

#[async_trait]
impl Platform for Connection {
    fn bot(&self) -> worker_shell::Bot<'_> {
        worker_shell::Bot {
            account: self.account.clone(),
            credentials: worker_shell::Credentials::Connection(self),
        }
    }
    fn repositories(&self) -> &[Repository] {
        &self.repos
    }
    async fn pulls(&self, repo: &Repository, branch: &str) -> Result<Vec<Value>> {
        Ok(self.api.pulls(repo, branch).await?)
    }
    async fn target(&self, slug: &str, sha: &str) -> Result<(Repository, Account)> {
        let repo = self.worker_repository(slug).await?;
        ensure!(repo.push, "GitHub account lacks push access");
        ensure!(
            self.api.commit_exists(&repo, sha).await?,
            "base commit unavailable on GitHub"
        );
        Ok((repo, self.account.clone()))
    }
    async fn draft(&self, repo: &Repository, head: &str, title: &str) -> Result<Value> {
        ensure!(
            self.repository(&repo.full_name).await?.id == repo.id,
            "repository changed"
        );
        Ok(self.api.draft(repo, head, title).await?)
    }
    async fn push(&self, path: &str, _: &str, i: &Intent) -> Result<()> {
        ensure!(
            self.repository(&i.slug).await?.id.to_string() == i.repo,
            "repository changed"
        );
        push(
            path,
            &format!("https://github.com/{}.git", i.slug),
            i,
            Some(&self.token),
        )
        .await
    }
}

// Never pass the selected account's credentials to the checkout, its hooks,
// credential helpers, SSH agent, user-configured URL rewrites or command line.
async fn push(path: &str, remote: &str, i: &Intent, token: Option<&str>) -> Result<()> {
    let objects = git(
        path,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "objects",
        ],
    )
    .await?;
    let scratch = tempfile::tempdir()?;
    let clean = || {
        let mut cmd = create_tokio_command("git");
        cmd.current_dir(scratch.path()).env_clear();
        for key in [
            "PATH",
            "SystemRoot",
            "TEMP",
            "TMP",
            "HTTPS_PROXY",
            "https_proxy",
            "NO_PROXY",
            "no_proxy",
            "SSL_CERT_FILE",
        ] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        cmd.env("HOME", scratch.path())
            .env("USERPROFILE", scratch.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "GIT_CONFIG_GLOBAL",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
            )
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GCM_INTERACTIVE", "never")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        cmd
    };
    ensure!(
        clean()
            .args(["init", "--bare", "--template=", "."])
            .status()
            .await?
            .success(),
        "cannot prepare isolated Git push"
    );
    let mut cmd = clean();
    cmd.env("GIT_ALTERNATE_OBJECT_DIRECTORIES", objects.trim());
    if let Some(token) = token {
        let auth = STANDARD.encode(format!("x-access-token:{}", token.trim()));
        cmd.env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "http.https://github.com/.extraHeader")
            .env("GIT_CONFIG_VALUE_0", format!("Authorization: Basic {auth}"));
    }
    let dest = format!("refs/heads/{}", i.branch);
    let status = tokio::time::timeout(
        Duration::from_secs(60),
        cmd.args([
            "-c",
            "http.followRedirects=false",
            "push",
            &format!("--force-with-lease={dest}:"),
            "--",
            remote,
            &format!("{}:{dest}", i.sha),
        ])
        .status(),
    )
    .await??;
    ensure!(
        status.success(),
        "push unconfirmed, inspect delivery and account permissions"
    );
    Ok(())
}

async fn publish_to(
    platform: &dyn Platform,
    host: &InstanceHost,
    queue: &Queue,
    ticket: u64,
    revision: u64,
    digest: &str,
) -> Result<()> {
    let r = review(host, ticket).await?;
    ensure!(
        r.eligible && revision == r.revision && digest == r.digest,
        "review the current eligible diff before publishing"
    );
    ensure!(
        !recorded(queue, ticket, &r).await?,
        "delivery already recorded, check the receipt"
    );
    let slug = github_slug(&r.remote).context("GitHub origin required")?;
    let (repository, bot) = platform.target(slug, &r.base).await?;
    let repo = repository.id.to_string();
    let title = format!("SuperAgent task {ticket} ({})", host.instance_id());
    let email = format!("{}+{}@users.noreply.github.com", bot.id, bot.login);
    let out = tokio::time::timeout(
        Duration::from_secs(30),
        create_tokio_command("git")
            .current_dir(&r.path)
            .env("GIT_AUTHOR_NAME", &bot.login)
            .env("GIT_COMMITTER_NAME", &bot.login)
            .env("GIT_AUTHOR_EMAIL", &email)
            .env("GIT_COMMITTER_EMAIL", &email)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .args([
                "-c",
                "commit.gpgSign=false",
                "commit-tree",
                &r.tree,
                "-p",
                &r.base,
                "-m",
                &title,
            ])
            .output(),
    )
    .await??;
    ensure!(out.status.success(), "unable to commit the verified tree");
    let sha = String::from_utf8(out.stdout)?.trim().to_owned();
    let intent = Intent {
        repo,
        slug: slug.into(),
        branch: r.branch,
        sha,
    };
    let digest = r.digest;
    // The earlier read avoids redundant API calls. Only this unique
    // reservation authorizes a push when two publishers race.
    let i = queue
        .run(move |b| {
            let inserted = b.journal.execute(
                "INSERT OR IGNORE INTO deliveries
             (ticket,revision,digest,repository,slug,branch,sha) VALUES(?,?,?,?,?,?,?)",
                params![
                    ticket,
                    revision,
                    digest,
                    intent.repo,
                    intent.slug,
                    intent.branch,
                    intent.sha
                ],
            )?;
            ensure!(
                inserted == 1,
                "delivery already recorded, check the receipt"
            );
            Ok(intent)
        })
        .await?;
    ensure!(allowed(host, ticket, revision, None)?, "ticket changed");
    platform.push(&r.path, &r.remote, &i).await?;
    ensure!(
        allowed(host, ticket, revision, None)?,
        "ticket changed after push"
    );
    let pr = platform.draft(&repository, &i.branch, &title).await?;
    record(host, queue, ticket, revision, i, &pr).await
}

pub(super) async fn reconcile(
    host: &InstanceHost,
    queue: &Queue,
    ticket: u64,
    revision: u64,
    connection: &Connection,
) -> Result<()> {
    let i = queue
        .run(move |b| {
            Ok(b.journal.query_row(
                "SELECT repository,slug,branch,sha FROM active_deliveries WHERE ticket=? AND revision=?",
                params![ticket, revision],
                |r| {
                    Ok(Intent {
                        repo: r.get(0)?,
                        slug: r.get(1)?,
                        branch: r.get(2)?,
                        sha: r.get(3)?,
                    })
                },
            )?)
        })
        .await?;
    let repo = connection.repository(&i.slug).await?;
    let prs = connection.api.pulls(&repo, &i.branch).await?;
    let [pr] = prs.as_slice() else {
        anyhow::bail!("no unique matching draft PR, inspect the branch on GitHub")
    };
    record(host, queue, ticket, revision, i, pr).await
}
fn verified_number(i: &Intent, pr: &Value) -> Result<u64> {
    let repo = i.repo.parse::<u64>()?;
    ensure!(
        pr["draft"] == true
            && pr["head"]["sha"] == i.sha
            && pr["head"]["ref"] == i.branch
            && pr["head"]["repo"]["id"] == repo
            && pr["base"]["repo"]["id"] == repo,
        "GitHub draft does not match delivery"
    );
    pr["number"]
        .as_u64()
        .filter(|n| *n > 0)
        .context("invalid PR number")
}
async fn record(
    host: &InstanceHost,
    queue: &Queue,
    ticket: u64,
    revision: u64,
    i: Intent,
    pr: &Value,
) -> Result<()> {
    let number = verified_number(&i, pr)?;
    let thread = queue.github_thread(i.repo, number).await?;
    host.submit(
        &format!("delivery/{ticket}/{revision}"),
        Command::Link { ticket, thread },
    )?;
    let url = format!("https://github.com/{}/pull/{number}", i.slug);
    queue
        .run(move |b| {
            let updated = b.journal.execute(
                "UPDATE deliveries SET number=?,url=? WHERE ticket=? AND revision=?
             AND (number IS NULL OR number=?)",
                params![number, url, ticket, revision, number],
            )?;
            ensure!(updated == 1, "delivery conflict");
            Ok(())
        })
        .await
}

#[cfg(test)]
pub(super) async fn exercise(
    host: &InstanceHost,
    queue: &Queue,
    ticket: u64,
    revision: u64,
    digest: &str,
    dir: &Path,
) -> Result<()> {
    let fixture = fixture_platform(dir)?;
    let (_, tree) = host
        .verified_workspace(&host.snapshot()?.tickets[0].assignment)
        .await?;
    tokio::fs::write(tree.join("new.txt"), "changed").await?;
    let stale = publish_to(fixture.as_ref(), host, queue, ticket, revision, digest)
        .await
        .unwrap_err();
    assert!(stale.to_string().contains("current eligible diff"));
    tokio::fs::write(tree.join("new.txt"), "new file").await?;
    publish_to(fixture.as_ref(), host, queue, ticket, revision, digest).await?;
    assert!(
        publish_to(fixture.as_ref(), host, queue, ticket, revision, digest,)
            .await
            .is_err()
    );
    let url: String = queue
        .run(|b| {
            Ok(b.journal
                .query_row("SELECT url FROM deliveries", [], |r| r.get(0))?)
        })
        .await?;
    assert_eq!(url, "https://github.com/fixture/sample/pull/9");
    assert_eq!(preview(host, queue, ticket).await?["can_publish"], false);
    assert!(github_slug("https://github.com.evil/fixture/sample").is_none());
    assert!(github_slug("https://github.com/../sample").is_none());
    assert!(github_slug("https://token@github.com/fixture/sample").is_none());
    Ok(())
}

#[cfg(test)]
pub(super) fn fixture_platform(dir: &Path) -> Result<Arc<dyn Platform>> {
    fixture_identity(dir, true)
}

#[cfg(test)]
pub(super) fn fixture_identity(dir: &Path, subscribed: bool) -> Result<Arc<dyn Platform>> {
    use openbitfun_services_core::process_manager::create_command;
    struct Fixture(PathBuf, Vec<Repository>);
    #[async_trait]
    impl Platform for Fixture {
        fn bot(&self) -> worker_shell::Bot<'_> {
            worker_shell::Bot {
                account: Account {
                    id: 999,
                    login: "bot".into(),
                },
                credentials: worker_shell::Credentials::Fixture(&self.0),
            }
        }
        fn repositories(&self) -> &[Repository] {
            &self.1
        }
        async fn pulls(&self, repo: &Repository, branch: &str) -> Result<Vec<Value>> {
            let mut pr = self.draft(repo, branch, "").await?;
            pr["user"] = json!({"id":999});
            pr["state"] = json!("open");
            Ok(vec![pr])
        }
        async fn target(&self, slug: &str, _: &str) -> Result<(Repository, Account)> {
            ensure!(slug == "fixture/sample", "unexpected repository");
            Ok((
                Repository {
                    id: 42,
                    full_name: slug.into(),
                    push: true,
                    default_branch: "main".into(),
                },
                Account {
                    id: 999,
                    login: "bot".into(),
                },
            ))
        }
        async fn draft(&self, _: &Repository, branch: &str, _: &str) -> Result<Value> {
            let sha = git(
                self.0.to_str().unwrap(),
                &["rev-parse", &format!("refs/heads/{branch}")],
            )
            .await?;
            Ok(
                json!({"number":9,"draft":true,"base":{"repo":{"id":42}},"head":{"sha":sha.trim(),"ref":branch,"repo":{"id":42}}}),
            )
        }
        async fn push(&self, path: &str, remote: &str, i: &Intent) -> Result<()> {
            ensure!(
                remote == "https://github.com/fixture/sample.git",
                "unexpected remote"
            );
            push(path, self.0.to_str().unwrap(), i, None).await
        }
    }
    let mut fixture = Fixture(
        dir.join("bare"),
        vec![Repository {
            id: 42,
            full_name: "fixture/sample".into(),
            push: true,
            default_branch: "main".into(),
        }],
    );
    ensure!(
        create_command("git")
            .args(["init", "--bare", "-q"])
            .arg(&fixture.0)
            .status()?
            .success(),
        "fixture failed"
    );
    if !subscribed {
        fixture.1.clear();
    }
    Ok(Arc::new(fixture))
}

#[test]
fn reported_pull_requires_matching_author_branch_repository_and_commit() {
    let repo = Repository {
        id: 42,
        full_name: "fixture/sample".into(),
        push: true,
        default_branch: "main".into(),
    };
    let bot = Account {
        id: 999,
        login: "bot".into(),
    };
    let good = json!({"number":9,"state":"open","user":{"id":999},"head":{"repo":{"id":42},"ref":"topic","sha":"abc"},"base":{"repo":{"id":42}}});
    let verify = |p: &Value| verify_worker_pull(p, 9, &repo, &bot, "topic", "abc");
    verify(&good).unwrap();
    for (field, bad) in [
        ("/number", json!(10)),
        ("/state", json!("closed")),
        ("/user/id", json!(123)),
        ("/head/ref", json!("other")),
        ("/head/sha", json!("old")),
        ("/base/repo/id", json!(17)),
        ("/head/repo/id", json!(17)),
    ] {
        let mut changed = good.clone();
        *changed.pointer_mut(field).unwrap() = bad;
        assert!(verify(&changed).is_err(), "{field}");
    }
}
