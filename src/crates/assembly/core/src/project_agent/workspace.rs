use super::*;
use crate::service::worktree::{WorktreeCreateRequest, WorktreeCreateResult, WorktreeService};
use engine::{Assignment, Resources};

impl ProjectHost {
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
    async fn validate_tree(&self, result: &WorktreeCreateResult) -> Result<PathBuf> {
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
            path != self.0.binding.repository && !self.0.root.starts_with(&path),
            "invalid worktree location"
        );
        let repo = crate::service::git::GitService::resolve_worktree_repository(
            &self.0.binding.repository,
        )
        .await?;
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
        let key = self.worktree_claim(a);
        let repo = self
            .0
            .binding
            .repository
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
        let path = self.validate_tree(&result).await?;
        let session =
            native::create_session(&self.0.root, &path, self.0.model.clone(), "Project worker")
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
    pub(super) async fn resources(&self, a: &Assignment) -> Result<Option<(Resources, PathBuf)>> {
        let Some(resources) = JsonFileStore
            .read_optional::<Resources>(&self.resource_path(a))
            .await?
        else {
            return Ok(None);
        };
        let key = self.worktree_claim(a);
        let result = WorktreeService::inspect_claim(&self.0.binding.repository, &key, &key)
            .await
            .map_err(|e| anyhow!("inspect assignment: {e:?}"))?
            .context("worktree receipt unavailable")?;
        let path = self.validate_tree(&result).await?;
        ensure!(
            resources.workspace.as_ref() == Some(&result.worktree.path)
                && resources.baseline.is_some()
                && resources.baseline == result.execution_target.base_commit,
            "assignment workspace changed"
        );
        Ok(Some((resources, path)))
    }
}
