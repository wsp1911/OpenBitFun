use super::*;
use crate::service::worktree::{WorktreeCreateRequest, WorktreeCreateResult, WorktreeService};
use engine::{Assignment, Resources};

impl InstanceHost {
    /// Opaque WorktreeService claim for the trusted host to release after
    /// delivery. Never expose it to the model or an external sender.
    pub fn worktree_claim(&self, assignment: &Assignment) -> String {
        format!(
            "project-agent-{}-{}-{}",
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
            s.policy.project.as_ref().is_some_and(|g| g.id == a.project)
                && s.tickets.iter().any(|t| t.assignment == *a),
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
                && result.execution_target.base_commit.as_deref() == Some(w.head.as_str()),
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
        self.0.ownership.ensure_local_workspace(&path)?;
        Ok(path)
    }
    pub(super) async fn prepare(&self, a: &Assignment) -> Result<Resources> {
        self.check_target(a)?;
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
            &self.0.root,
            &path,
            self.0.worker_model.clone(),
            "Project worker",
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
    /// Resolve only a current, granted assignment through its original Git claim.
    pub async fn verified_worktree(&self, assignment: &Assignment) -> Result<(Resources, PathBuf)> {
        self.check_target(assignment)?;
        self.resources(assignment)
            .await?
            .context("worker has no worktree")
    }

    pub(super) async fn resources(&self, a: &Assignment) -> Result<Option<(Resources, PathBuf)>> {
        let Some(resources) = JsonFileStore
            .read_optional::<Resources>(&self.resource_path(a))
            .await?
        else {
            return Ok(None);
        };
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
