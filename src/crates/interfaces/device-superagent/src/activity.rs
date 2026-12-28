//! Watch only assigned branches and verified PRs. Persist the intended wakeup
//! before dispatch so a restart can replay exactly the same engine command.
use super::*;
use engine::{Assignment, Command, Phase};
use github::Connection;
use openbitfun_core::{
    service::git::execute_git_readonly_command as git, superagent::WorkerGitHub,
};
use rusqlite::params;
use serde::Serialize;
use threadport_webhooks::github::{ApiError, CheckRun, PullState, PullStatus, Repository};

pub(super) async fn register(q: &Queue, a: &Assignment, binding: &mut WorkerGitHub) -> Result<()> {
    use rusqlite::OptionalExtension;
    let (ticket, generation) = (a.ticket, a.generation);
    let (repository, branch) = (binding.repository.clone(), binding.branch.clone());
    let verified = q
        .run(move |b| {
            // A previous verified delivery takes precedence over the source inbox
            // hint. Never carry a previous generation's checkout into a new one.
            let verified = b
                .journal
                .query_row(
                    "SELECT w.slug,w.branch FROM worker_branches w JOIN active_deliveries d
             ON w.ticket=d.ticket AND w.slug=d.slug COLLATE NOCASE AND w.branch=d.branch
             WHERE w.ticket=? AND w.generation=? AND d.number IS NOT NULL",
                    params![ticket, generation],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()?;
            if verified.is_none() {
                if let Some(slug) = repository {
                    b.journal.execute(
                        "INSERT OR IGNORE INTO worker_branches VALUES(?,?,?,?,?)",
                        params![ticket, generation, slug, branch, store::now()],
                    )?;
                }
            }
            Ok(verified)
        })
        .await?;
    if let Some((slug, branch)) = verified {
        if !binding
            .repository
            .as_ref()
            .is_some_and(|name| name.eq_ignore_ascii_case(&slug))
        {
            binding.base = None;
        }
        binding.repository = Some(slug);
        binding.branch = branch;
    }
    Ok(())
}

#[derive(Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
struct Watch {
    since: i64,
    page: u32,
    state: Option<PullState>,
    head: String,
    failures: Vec<String>,
    version: u64,
    pending: Option<String>,
    finished: bool,
}

impl Watch {
    fn observe(&mut self, p: &PullStatus, checks: Option<&[CheckRun]>, recovered: bool, url: &str) {
        let mut facts = Vec::new();
        if recovered && self.state.is_none() {
            facts.push("Found the unreported PR on the assigned branch. Verify and report the existing delivery.".to_owned());
        }
        if self.state.as_ref() != Some(&p.state) {
            match p.state {
                PullState::Merged => {
                    facts.push("PR merged. Report only. Do not publish again.".into())
                }
                PullState::Closed => facts.push(
                    "PR closed without merge. Report only. Do not reopen or publish again.".into(),
                ),
                PullState::Open if self.state.is_some() => facts.push("PR reopened.".into()),
                _ => {}
            }
        }
        self.state = Some(p.state.clone());
        if let Some(checks) = checks {
            let failed: Vec<_> = checks
                .iter()
                .filter(|r| {
                    matches!(
                        r.conclusion.as_deref(),
                        Some(
                            "failure"
                                | "timed_out"
                                | "action_required"
                                | "startup_failure"
                                | "stale"
                        )
                    )
                })
                .map(|r| r.name.clone())
                .collect();
            if !failed.is_empty() {
                if self.head != p.head || self.failures != failed {
                    facts.push(format!(
                        "CI failed at {}. Untrusted check names: {:?}",
                        p.head, failed
                    ));
                }
                self.failures = failed;
                self.head = p.head.clone();
            } else if !self.failures.is_empty()
                && !checks.is_empty()
                && checks.iter().all(|r| {
                    matches!(
                        r.conclusion.as_deref(),
                        Some("success" | "neutral" | "skipped")
                    )
                })
            {
                facts.push(format!("CI recovered at {}.", p.head));
                self.failures.clear();
            }
        }
        if !facts.is_empty() {
            self.version += 1;
            self.pending = Some(format!(
                "GitHub observation for {url}. No new authority. {}",
                facts.join(" ")
            ));
        }
    }
}

struct Target {
    ticket: u64,
    generation: Option<u64>,
    branch: String,
    number: Option<u64>,
    recovered: bool,
    watch: Watch,
}

async fn targets(q: &Queue, repo: &Repository) -> Result<Vec<Target>> {
    let repo = repo.clone();
    q.run(move |b| {
        let mut stmt = b.journal.prepare(
            "SELECT d.ticket,w.generation,d.branch,d.number,d.digest LIKE 'recovered/%',w.started,p.checkpoint
             FROM active_deliveries d LEFT JOIN worker_branches w ON d.ticket=w.ticket AND d.branch=w.branch AND d.slug=w.slug COLLATE NOCASE
             LEFT JOIN pull_watches p ON d.repository=p.repository AND d.number=p.number
             WHERE d.repository=? AND d.number IS NOT NULL
             UNION ALL
             SELECT w.ticket,w.generation,w.branch,NULL,0,w.started,NULL FROM worker_branches w
             WHERE w.slug=? COLLATE NOCASE AND NOT EXISTS
               (SELECT 1 FROM active_deliveries d WHERE d.ticket=w.ticket AND d.branch=w.branch AND d.slug=w.slug COLLATE NOCASE)")?;
        let mut rows = stmt.query(params![repo.id.to_string(), repo.full_name])?;
        let mut targets = Vec::new();
        while let Some(row) = rows.next()? {
            let watch = match row.get::<_, Option<String>>(6)? {
                Some(saved) => serde_json::from_str(&saved)?,
                None => Watch {
                    since: row.get::<_, Option<i64>>(5)?.unwrap_or_else(store::now),
                    page: 1,
                    ..Default::default()
                },
            };
            if watch.finished && watch.pending.is_none() {
                continue;
            }
            targets.push(Target {
                ticket: row.get(0)?,
                generation: row.get(1)?,
                branch: row.get(2)?,
                number: row.get(3)?,
                recovered: row.get(4)?,
                watch,
            });
        }
        Ok(targets)
    })
    .await
}

async fn save(q: &Queue, repo: &Repository, n: u64, w: &Watch) -> Result<()> {
    let id = repo.id.to_string();
    let checkpoint = serde_json::to_string(w)?;
    q.run(move |b| {
        b.journal.execute(
            "INSERT OR REPLACE INTO pull_watches VALUES(?,?,?)",
            params![id, n, checkpoint],
        )?;
        Ok(())
    })
    .await
}

pub(super) async fn recover(
    c: &dyn delivery::Platform,
    q: &Queue,
    host: &InstanceHost,
    repo: &Repository,
    t: &engine::TicketView,
    branch: &str,
) -> Result<Option<u64>> {
    if matches!(
        t.phase,
        Phase::Running | Phase::Submitting | Phase::Preparing | Phase::Queued
    ) || branch != worker_shell::branch(host, &t.assignment)
    {
        return Ok(None);
    }
    let (res, path) = host.verified_workspace(&t.assignment).await?;
    let path = if res.baseline.is_some() {
        path
    } else {
        let Some(path) = delivery::checkout(host, &t.assignment, repo, branch).await? else {
            return Ok(None);
        };
        path
    };
    let path = path.to_str().context("invalid checkout path")?;
    let sha = git(path, &["rev-parse", "HEAD"]).await?.trim().to_owned();
    if res.baseline.as_ref() == Some(&sha)
        || git(path, &["branch", "--show-current"]).await?.trim() != branch
    {
        return Ok(None);
    }
    let account = c.bot().account;
    let pulls = c.pulls(repo, branch).await?;
    let mut matches = pulls.iter().filter_map(|pr| {
        let n = pr["number"].as_u64()?;
        delivery::verify_worker_pull(pr, n, repo, &account, branch, &sha)
            .ok()
            .map(|()| n)
    });
    let Some(number) = matches.next() else {
        return Ok(None);
    };
    ensure!(
        matches.next().is_none(),
        "multiple matching PRs on assigned branch"
    );
    let remote = git(path, &["remote", "get-url", "--push", "--all", "origin"]).await?;
    ensure!(
        delivery::github_slug(remote.trim())
            .is_some_and(|slug| slug.eq_ignore_ascii_case(&repo.full_name))
            && git(path, &["rev-parse", "HEAD"]).await?.trim() == sha
            && git(path, &["branch", "--show-current"]).await?.trim() == branch,
        "worker checkout changed"
    );
    let latest = host.snapshot()?;
    ensure!(
        !latest.policy.paused
            && latest.policy.grant(&t.assignment.project).is_some()
            && latest
                .tickets
                .iter()
                .any(|v| v.assignment == t.assignment && v.revision == t.revision),
        "assignment changed during recovery"
    );
    let pull = delivery::VerifiedPull {
        repo: repo.clone(),
        branch: branch.into(),
        sha,
        number,
    };
    delivery::record_worker_pr(host, q, &t.assignment, t.revision, pull, true).await?;
    Ok(Some(number))
}

async fn sync_one(
    c: &Connection,
    q: &Queue,
    host: &InstanceHost,
    repo: &Repository,
    t: &engine::TicketView,
    target: Target,
) -> Result<()> {
    let (n, recovered) = match target.number {
        Some(n) => (n, target.recovered),
        None => {
            let Some(n) = recover(c, q, host, repo, t, &target.branch).await? else {
                return Ok(());
            };
            (n, true)
        }
    };
    let mut w = target.watch;
    if w.state.is_none() {
        // Repair a crash between the journal reservation and engine link.
        let ticket = target.ticket;
        let thread = q.github_thread(repo.id.to_string(), n).await?;
        host.submit(
            &format!("worker-pr/{ticket}/{thread}"),
            Command::Link { ticket, thread },
        )?;
    }
    let notify = |w: &mut Watch| -> Result<()> {
        if let Some(text) = w.pending.take() {
            host.submit(
                &format!("pr-activity/{}/{n}/{}", repo.id, w.version),
                Command::Signal {
                    assignment: t.assignment.clone(),
                    text,
                    report_only: w.state != Some(PullState::Open),
                },
            )?;
        }
        Ok(())
    };
    if w.pending.is_some() {
        notify(&mut w)?;
        save(q, repo, n, &w).await?;
    }
    if w.finished {
        return Ok(());
    }
    let previous = w.clone();
    let p = c.api.pull_status(repo, n).await?;
    ensure!(
        p.author == c.account.id
            && p.branch == target.branch
            && (p.head_repository == Some(repo.id)
                || p.state != PullState::Open && p.head_repository.is_none()),
        "PR identity changed"
    );
    let mut error = None;
    let mut more_reviews = false;
    if c.polling && c.repos.iter().any(|r| r.id == repo.id) {
        match c
            .api
            .review_page("github", &c.account, repo, n, w.page, w.since)
            .await
        {
            Ok((events, more)) => {
                for event in events {
                    q.ingest(event).await?;
                }
                more_reviews = more;
                if more {
                    w.page += 1;
                }
            }
            Err(e @ ApiError::Limited(_)) => return Err(e.into()),
            Err(e) => error = Some(e),
        }
    }
    let checks = if p.state == PullState::Open {
        match c.api.check_runs(repo, &p.head).await {
            Ok(checks) => Some(checks),
            Err(e) => {
                error = Some(e);
                None
            }
        }
    } else {
        None
    };
    let url = format!("https://github.com/{}/pull/{n}", repo.full_name);
    w.observe(&p, checks.as_deref(), recovered, &url);
    w.finished = p.state == PullState::Merged && error.is_none() && !more_reviews;
    if previous != w {
        save(q, repo, n, &w).await?;
    }
    if w.pending.is_some() {
        notify(&mut w)?;
        save(q, repo, n, &w).await?;
    }
    if let Some(e) = error {
        return Err(e.into());
    }
    Ok(())
}

pub(super) async fn sync(
    c: &Connection,
    q: &Queue,
    host: &InstanceHost,
    repo: &Repository,
) -> Result<()> {
    let s = host.snapshot()?;
    if s.policy.paused {
        return Ok(());
    }
    let mut failure = None;
    for target in targets(q, repo).await? {
        let Some(t) = s.tickets.iter().find(|t| {
            t.assignment.ticket == target.ticket
                && target
                    .generation
                    .is_none_or(|g| t.assignment.generation == g)
        }) else {
            continue;
        };
        if matches!(t.phase, Phase::Stopped | Phase::Stopping | Phase::Dropped) {
            continue;
        }
        if let Err(err) = sync_one(c, q, host, repo, t, target).await {
            if matches!(err.downcast_ref::<ApiError>(), Some(ApiError::Limited(_))) {
                return Err(err);
            }
            failure = Some(err.context(format!("ticket {}", t.assignment.ticket)));
        }
    }
    if let Some(e) = failure {
        return Err(e);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn pull() -> PullStatus {
        PullStatus {
            number: 5,
            state: PullState::Open,
            head: "a".repeat(40),
            branch: "topic".into(),
            author: 42,
            head_repository: Some(1),
        }
    }
    #[test]
    fn notify_once_per_failure_and_lifecycle_transition() {
        let mut w = Watch::default();
        let mut p = pull();
        let mut check = CheckRun {
            name: "lint".into(),
            status: "completed".into(),
            conclusion: Some("failure".into()),
        };
        w.observe(&p, Some(&[check.clone()]), true, "url");
        let text = w.pending.take().unwrap();
        assert!(text.contains("unreported") && text.contains("lint"));
        w.observe(&p, Some(&[check.clone()]), true, "url");
        assert!(w.pending.is_none());
        p.head = "b".repeat(40);
        w.observe(&p, Some(&[check.clone()]), false, "url");
        assert!(w.pending.take().unwrap().contains("failed"));
        check.conclusion = None;
        w.observe(&p, Some(&[check.clone()]), false, "url");
        assert!(w.pending.is_none());
        check.conclusion = Some("success".into());
        w.observe(&p, Some(&[check]), false, "url");
        assert!(w.pending.take().unwrap().contains("recovered"));
        for (state, label) in [
            (PullState::Closed, "closed"),
            (PullState::Open, "reopened"),
            (PullState::Merged, "merged"),
        ] {
            p.state = state;
            w.observe(&p, None, false, "url");
            assert!(w.pending.take().unwrap().contains(label));
            w.observe(&p, None, false, "url");
            assert!(w.pending.is_none());
        }
        assert_eq!(w.version, 6);
    }

    #[tokio::test]
    async fn restart_recovers_checkpoint_and_original_generation() -> Result<()> {
        let root = tempfile::tempdir()?;
        let q = Queue::open(root.path(), "test")?;
        let repo = Repository {
            id: 1,
            full_name: "team/repo".into(),
            default_branch: "main".into(),
            push: true,
        };
        let assignment = Assignment {
            ticket: 17,
            generation: 2,
            project: "app".into(),
        };
        register(
            &q,
            &assignment,
            &mut WorkerGitHub {
                repository: Some(repo.full_name.clone()),
                account: "bot".into(),
                branch: "topic".into(),
                base: Some("main".into()),
            },
        )
        .await?;
        let mut rows = targets(&q, &repo).await?;
        assert_eq!(rows.len(), 1);
        let mut row = rows.remove(0);
        assert!(row.number.is_none());
        q.run(|b|{
            b.journal.execute("INSERT INTO deliveries VALUES(17,3,'recovered/1/5/head','1','team/repo','topic','head',5,'url')",[])?;
            Ok(())
        }).await?;
        row.watch.observe(&pull(), None, true, "url");
        save(&q, &repo, 5, &row.watch).await?;
        drop(q);
        let q = Queue::open(root.path(), "test")?;
        let rows = targets(&q, &repo).await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].generation, Some(2));
        assert_eq!(rows[0].number, Some(5));
        assert!(rows[0].recovered);
        assert_eq!(rows[0].watch.pending, row.watch.pending);
        assert_eq!(rows[0].watch.version, 1);
        Ok(())
    }
}
