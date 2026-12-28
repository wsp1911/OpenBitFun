use super::*;
use crate::service::worktree::{WorktreeCreateRequest, WorktreeCreateResult, WorktreeService};
use engine::{Assignment, Resources};

impl InstanceHost {
    /// Opaque WorktreeService claim for the trusted host to release after
    /// delivery. Never expose it to the model or an external sender.
    pub fn worktree_claim(&self, assignment: &Assignment) -> String {
        format!(
            "superagent-{}-{}-{}",
            self.main_session(),
            assignment.ticket,
            assignment.generation
        )
    }
    fn resource_path(&self, a: &Assignment) -> PathBuf {
        self.0.root.join(format!("{}.json", self.worktree_claim(a)))
    }
    fn repository(&self, a: &Assignment) -> Result<&Path> {
        self.0
            .binding
            .repositories
            .get(&a.project)
            .map(PathBuf::as_path)
            .context("unknown assignment project")
    }
    pub(super) fn check_target(&self, a: &Assignment) -> Result<()> {
        let s = self.snapshot()?;
        ensure!(
            s.policy.grant(&a.project).is_some() && s.tickets.iter().any(|t| t.assignment == *a),
            "inactive assignment project"
        );
        Ok(())
    }
    async fn validate_tree(
        &self,
        repository: &Path,
        result: &WorktreeCreateResult,
    ) -> Result<PathBuf> {
        let w = &result.worktree;
        ensure!(
            !w.missing
                && !w.is_main
                && w.path == result.execution_target.root_path
                && result.execution_target.base_commit.is_some(),
            "managed worktree unavailable"
        );
        let path = std::fs::canonicalize(&w.path)?;
        ensure!(
            path != repository && !self.0.root.starts_with(&path),
            "invalid worktree location"
        );
        let repo = crate::service::git::GitService::resolve_worktree_repository(repository).await?;
        let worker = crate::service::git::GitService::resolve_worktree_repository(&path).await?;
        ensure!(
            worker.query_path == path
                && worker.worktree_git_marker.is_file()
                && worker.common_git_dir == repo.common_git_dir,
            "worker no longer belongs to project"
        );
        // HEAD moves when the worker commits. Keep the original receipt as
        // the immutable baseline, and reject unrelated or rewound histories.
        let base = result
            .execution_target
            .base_commit
            .as_deref()
            .context("missing baseline")?;
        if base != w.head {
            crate::service::git::execute_git_readonly_command(
                &w.path,
                &[
                    "--no-replace-objects",
                    "merge-base",
                    "--is-ancestor",
                    base,
                    "HEAD",
                ],
            )
            .await
            .context("worker HEAD is not descended from its assignment baseline")?;
        }
        if !self.uses_product_sessions() {
            self.0.ownership.ensure_local_workspace(&path)?;
        }
        Ok(path)
    }
    pub(super) async fn prepare(&self, a: &Assignment, goal: &engine::Goal) -> Result<Resources> {
        self.check_target(a)?;
        if !self.0.binding.repositories.contains_key(&a.project) {
            return self.prepare_directory(a, goal).await;
        }
        // Only installations with a pre-existing local Git grant use this path.
        let repository = self.repository(a)?;
        let key = self.worktree_claim(a);
        let repo = repository
            .to_str()
            .context("invalid repository path")?
            .to_owned();
        let result = WorktreeService::create(WorktreeCreateRequest {
            request_id: key.clone(),
            project_workspace_id: None,
            project_workspace_path: repo.clone(),
            source_workspace_path: Some(repo),
            base_ref: Some("HEAD".into()),
            copy_local_changes: false,
            claimed_by: Some(key),
        })
        .await
        .map_err(|e| anyhow!("prepare assignment: {e:?}"))?;
        let path = self.validate_tree(repository, &result).await?;
        let session = native::create_session(
            self.0.io.product_model(true),
            true,
            &self.0.root,
            &path,
            self.0.worker_model.clone(),
            "SuperAgent Worker",
        )
        .await?;
        let resources = Resources {
            session,
            workspace: Some(result.worktree.path),
            baseline: result.execution_target.base_commit,
        };
        JsonFileStore
            .write_atomic_strict(&self.resource_path(a), &resources)
            .await?;
        Ok(resources)
    }
    /// Resolve only a current, granted assignment through its host receipt.
    pub async fn verified_workspace(
        &self,
        assignment: &Assignment,
    ) -> Result<(Resources, PathBuf)> {
        self.check_target(assignment)?;
        self.resources(assignment)
            .await?
            .context("worker has no workspace")
    }

    pub(super) async fn resources(&self, a: &Assignment) -> Result<Option<(Resources, PathBuf)>> {
        let Some(resources) = JsonFileStore
            .read_optional::<Resources>(&self.resource_path(a))
            .await?
        else {
            return Ok(None);
        };
        if resources.baseline.is_none() {
            let path = self.directory(a, &resources).await?;
            return Ok(Some((resources, path)));
        }
        let key = self.worktree_claim(a);
        let repository = self.repository(a)?;
        let result = WorktreeService::inspect_claim(repository, &key, &key)
            .await
            .map_err(|e| anyhow!("inspect assignment: {e:?}"))?
            .context("worktree receipt unavailable")?;
        let path = self.validate_tree(repository, &result).await?;
        ensure!(
            resources.workspace.as_ref() == Some(&result.worktree.path)
                && resources.baseline.is_some()
                && resources.baseline == result.execution_target.base_commit,
            "assignment workspace changed"
        );
        Ok(Some((resources, path)))
    }
}

// This receipt lives outside the task directory. The checkout, if any, is
// Worker-owned and may change without changing the session's workspace ID.
#[derive(Serialize, Deserialize)]
struct DirectoryReceipt {
    assignment: Assignment,
    root: PathBuf,
    #[cfg(unix)]
    identity: (u64, u64),
}

fn task_slug(goal: &engine::Goal) -> String {
    let value = goal.workspace_name.as_deref().unwrap_or(&goal.objective);
    let slug = value
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        .to_ascii_lowercase();
    let short = slug[..slug.len().min(48)].trim_end_matches('-');
    if short.is_empty() {
        "task".into()
    } else {
        short.into()
    }
}

impl InstanceHost {
    fn directory_receipt(&self, a: &Assignment) -> PathBuf {
        self.resource_path(a).with_extension("directory.json")
    }

    async fn prepare_directory(&self, a: &Assignment, goal: &engine::Goal) -> Result<Resources> {
        let root = self
            .0
            .io
            .work_root()
            .map(PathBuf::from)
            .unwrap_or_else(|| self.0.root.join("work"));
        ensure!(root.is_absolute(), "absolute task root required");
        tokio::fs::create_dir_all(&root).await?;
        let parent = tokio::fs::canonicalize(&root).await?;
        ensure!(
            !parent.starts_with(self.main_workspace())
                && !parent.ancestors().any(|p| p.join(".git").exists()),
            "task root cannot be inside a repository or the main workspace"
        );
        if self.0.io.work_root().is_none() {
            ensure!(root == parent, "task root cannot be redirected");
        }
        let path = parent.join(format!(
            "{}-{:.8}",
            task_slug(goal),
            uuid::Uuid::new_v4().simple().to_string()
        ));
        tokio::fs::create_dir(&path).await?;
        let receipt = DirectoryReceipt {
            assignment: a.clone(),
            root: path.clone(),
            #[cfg(unix)]
            identity: identity(&path)?,
        };
        JsonFileStore
            .write_atomic_strict(&self.directory_receipt(a), &receipt)
            .await?;
        if !self.uses_product_sessions() {
            self.0.ownership.ensure_local_workspace(&path)?;
        }
        let session = native::create_session(
            self.0.io.product_model(true),
            true,
            &self.0.root,
            &path,
            self.0.worker_model.clone(),
            &goal.objective,
        )
        .await?;
        let resources = Resources {
            session,
            workspace: Some(path.to_str().context("invalid workspace path")?.into()),
            baseline: None,
        };
        JsonFileStore
            .write_atomic_strict(&self.resource_path(a), &resources)
            .await?;
        Ok(resources)
    }
    async fn directory(&self, a: &Assignment, res: &Resources) -> Result<PathBuf> {
        let receipt = JsonFileStore
            .read_optional::<DirectoryReceipt>(&self.directory_receipt(a))
            .await?
            .context("missing task receipt")?;
        let path = receipt.root;
        ensure!(
            receipt.assignment == *a
                && res.workspace.as_deref().map(Path::new) == Some(path.as_path())
                && path.is_dir()
                && tokio::fs::canonicalize(&path).await? == path,
            "task workspace changed"
        );
        #[cfg(unix)]
        ensure!(
            identity(&path)? == receipt.identity,
            "task directory replaced"
        );
        Ok(path)
    }

    pub async fn workspace_repositories(&self, a: &Assignment) -> Result<Vec<PathBuf>> {
        let (_, root) = self.verified_workspace(a).await?;
        tokio::task::spawn_blocking(move || {
            let catalog = openbitfun_services_integrations::git::discovery::scan(&root)
                .map_err(anyhow::Error::msg)?;
            ensure!(!catalog.incomplete, "incomplete repository discovery");
            Ok(catalog
                .repositories
                .into_iter()
                .map(|r| PathBuf::from(r.path))
                .collect())
        })
        .await?
    }
}
#[cfg(unix)]
fn identity(path: &Path) -> Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::symlink_metadata(path)?;
    Ok((m.dev(), m.ino()))
}

impl InstanceHost {
    /// An operator may remove exactly one retired directory. The control
    /// request never carries a filesystem path. Keep ticket/session history.
    pub async fn cleanup_directory(
        &self,
        ticket: Id,
        generation: u64,
        revision: u64,
    ) -> Result<()> {
        let t = self
            .snapshot()?
            .tickets
            .into_iter()
            .find(|t| t.assignment.ticket == ticket)
            .context("unknown ticket")?;
        ensure!(
            t.revision == revision
                && (generation < t.assignment.generation || t.phase == engine::Phase::Stopped),
            "stop the current task before cleanup"
        );
        let attempt = self
            .attempts(ticket)?
            .into_iter()
            .find(|a| a.assignment.generation == generation)
            .context("unknown attempt")?;
        let res = attempt.resources.context("no workspace")?;
        ensure!(
            res.baseline.is_none() && !self.session_running(&res.session),
            "workspace in use or managed externally"
        );
        let path = self.directory(&attempt.assignment, &res).await?;
        // Detach the verified directory first. A newly created directory at
        // the old path must never become the target of recursive deletion.
        let retired = path.with_file_name(format!(".retired-{}", uuid::Uuid::new_v4()));
        tokio::fs::rename(&path, &retired).await?;
        #[cfg(unix)]
        {
            let receipt = JsonFileStore
                .read_optional::<DirectoryReceipt>(&self.directory_receipt(&attempt.assignment))
                .await?
                .context("missing task receipt")?;
            ensure!(
                identity(&retired)? == receipt.identity,
                "directory changed during cleanup"
            );
        }
        tokio::fs::remove_dir_all(retired).await?;
        Ok(())
    }
}
