//! The operator approves an immutable tree, parent, repository and ticket
//! revision. No model tool can create a commit or supply a ref or a PR URL.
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

fn github_slug(remote: &str) -> Option<&str> {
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
    digest: String,
    revision: u64,
    eligible: bool,
}
fn allowed(host: &InstanceHost, ticket: u64, revision: u64) -> Result<bool> {
    let s = host.snapshot()?;
    Ok(!s.policy.paused
        && s.policy.allow_write
        && s.tickets.iter().any(|t| {
            t.assignment.ticket == ticket
                && t.revision == revision
                && t.phase == Phase::Ready
                && s.policy
                    .project
                    .as_ref()
                    .is_some_and(|p| p.id == t.assignment.project && p.allow_write)
        })
        && !s.running.iter().any(|r| r.assignment.ticket == ticket))
}
async fn review(host: &InstanceHost, ticket: u64) -> Result<Review> {
    let t = host
        .snapshot()?
        .tickets
        .into_iter()
        .find(|t| t.assignment.ticket == ticket)
        .context("unknown ticket")?;
    let (res, path) = host.verified_worktree(&t.assignment).await?;
    let path = path.to_str().context("invalid worktree")?.to_owned();
    let base = res.baseline.context("no baseline")?;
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
    let branch = format!("superagent/{}/{ticket}-{revision}", host.main_session());
    let digest = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&(
            &branch,
            &base,
            &tree,
            &remote,
            &t.assignment
        ))?)
    );
    let eligible = !patch.is_empty()
        && !patch.contains("GIT binary patch")
        && !patch.contains('\u{fffd}')
        && github_slug(&remote).is_some()
        && allowed(host, ticket, revision)?;
    Ok(Review {
        path,
        base,
        tree,
        patch,
        remote,
        branch,
        digest,
        revision,
        eligible,
    })
}

async fn recorded(queue: &Queue, ticket: u64, revision: u64) -> Result<bool> {
    queue
        .run(move |b| {
            Ok(b.journal.query_row(
                "SELECT EXISTS(SELECT 1 FROM deliveries WHERE ticket=? AND revision=?)",
                params![ticket, revision],
                |row| row.get(0),
            )?)
        })
        .await
}

pub(super) async fn preview(host: &InstanceHost, queue: &Queue, ticket: u64) -> Result<Value> {
    let r = review(host, ticket).await?;
    let can_publish = r.eligible && !recorded(queue, ticket, r.revision).await?;
    Ok(
        json!({"ticket":ticket,"revision":r.revision,"digest":r.digest,"base":r.base,
        "patch":r.patch,"repository":github_slug(&r.remote),"branch":r.branch,"can_publish":can_publish}),
    )
}

struct Intent {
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
trait Platform: Sync {
    async fn target(&self, slug: &str, sha: &str) -> Result<(Repository, Account)>;
    async fn draft(&self, repo: &Repository, head: &str, title: &str) -> Result<Value>;
    async fn push(&self, path: &str, remote: &str, i: &Intent) -> Result<()>;
}

#[async_trait]
impl Platform for Connection {
    async fn target(&self, slug: &str, sha: &str) -> Result<(Repository, Account)> {
        let repo = self.repository(slug).await?;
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
        !recorded(queue, ticket, revision).await?,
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
    ensure!(out.status.success(), "unable to commit the approved tree");
    let sha = String::from_utf8(out.stdout)?.trim().to_owned();
    let intent = Intent {
        repo,
        slug: slug.into(),
        branch: r.branch,
        sha,
    };
    let digest = r.digest;
    // The earlier read avoids redundant API calls. Only this unique
    // reservation authorizes a push when two controllers approve together.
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
    ensure!(allowed(host, ticket, revision)?, "ticket changed");
    platform.push(&r.path, &r.remote, &i).await?;
    ensure!(
        allowed(host, ticket, revision)?,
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
                "SELECT repository,slug,branch,sha FROM deliveries WHERE ticket=? AND revision=?",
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
    let thread = store::thread("github", &[i.repo, number.to_string()])?;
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
    use openbitfun_services_core::process_manager::create_command;
    struct Fixture(PathBuf);
    #[async_trait]
    impl Platform for Fixture {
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
    let fixture = Fixture(dir.join("bare"));
    ensure!(
        create_command("git")
            .args(["init", "--bare", "-q"])
            .arg(&fixture.0)
            .status()?
            .success(),
        "fixture failed"
    );
    let (_, tree) = host
        .verified_worktree(&host.snapshot()?.tickets[0].assignment)
        .await?;
    tokio::fs::write(tree.join("new.txt"), "changed").await?;
    let stale = publish_to(&fixture, host, queue, ticket, revision, digest)
        .await
        .unwrap_err();
    assert!(stale.to_string().contains("current eligible diff"));
    tokio::fs::write(tree.join("new.txt"), "new file").await?;
    publish_to(&fixture, host, queue, ticket, revision, digest).await?;
    assert!(publish_to(&fixture, host, queue, ticket, revision, digest)
        .await
        .is_err());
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
