//! Worker-only tools. Permission for an exact invocation is requested by the
//! SDK before it invokes these callbacks. Validate the live assignment again.
use super::*;
use openbitfun_services_core::{
    process_manager::create_tokio_command, process_tree::ProcessTreeChild,
};
use serde_json::json;
use std::process::Stdio;
use tokio::io::{AsyncRead, AsyncReadExt};

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct List {
    /// Directory relative to this worktree. Defaults to ".".
    directory: Option<String>,
}
#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct Search {
    directory: Option<String>,
    query: String,
}
#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct Tests {
    command: Suite,
}

#[derive(Deserialize, schemars::JsonSchema)]
enum Suite {
    #[serde(rename = "node --test")]
    Node,
    #[serde(rename = "cargo test --offline")]
    Rust,
    #[serde(rename = "python3 -I -m unittest discover")]
    Python,
}

impl Identity {
    fn check_worker(&self, ctx: &ToolContext, write: bool) -> Result<&Run> {
        self.validate(ctx)?;
        let Authority::Worker(run) = &self.authority else {
            anyhow::bail!("worker required")
        };
        let context = self.host.engine()?.worker_context(run)?;
        ensure!(
            !write || context.mandate.goal.scope == Scope::Write,
            "write scope required"
        );
        Ok(run)
    }
    async fn inspect(
        &self,
        ctx: ToolContext,
        fs: Arc<WorkspaceWriter>,
        directory: Option<String>,
        query: Option<String>,
    ) -> Result<Value> {
        self.check_worker(&ctx, false)?;
        let listing = tokio::task::spawn_blocking(move || {
            fs.inspect(
                Path::new(directory.as_deref().unwrap_or(".")),
                query.as_deref(),
            )
        })
        .await??;
        self.check_worker(&ctx, false)?;
        Ok(json!({"entries":listing.entries,"incomplete":listing.incomplete}))
    }
}

pub(super) fn register(
    mut builder: AgentBuilder,
    id: &Identity,
    workspace: &Path,
    write: bool,
) -> Result<AgentBuilder> {
    let fs = Arc::new(WorkspaceWriter::open(workspace)?);
    let files = fs.clone();
    let role = id.clone();
    builder = builder.tool(Tool::new(
        "ListFiles",
        "List up to 100 entries in one worktree directory. Directories end in /.",
        move |args: List, ctx| {
            let role = role.clone();
            let files = files.clone();
            async move { role.inspect(ctx, files, args.directory, None).await }
        },
    )?)?;
    let role = id.clone();
    builder = builder.tool(Tool::new(
        "SearchFiles",
        "Find literal text recursively in UTF-8 files. Returns path:line excerpts.",
        move |args: Search, ctx| {
            let role = role.clone();
            let files = fs.clone();
            async move {
                ensure!(
                    !args.query.trim().is_empty(),
                    "nonempty search text required"
                );
                role.inspect(ctx, files, args.directory, Some(args.query))
                    .await
            }
        },
    )?)?;
    if write {
        let role = id.clone();
        let root = workspace.to_owned();
        builder = builder.tool(Tool::new(
            "RunTests",
            "Request approval to run trusted worktree tests without a sandbox.",
            move |args: Tests, ctx| {
                let role = role.clone();
                let root = root.clone();
                async move {
                    let run = role.check_worker(&ctx, true)?;
                    let (_, tree) = role.host.verified_worktree(&run.assignment).await?;
                    ensure!(tree == root, "worktree changed");
                    role.check_worker(&ctx, true)?;
                    let result = execute(&tree, args.command, &ctx.cancellation).await?;
                    role.check_worker(&ctx, true)?;
                    Ok(result)
                }
            },
        )?)?;
    }
    Ok(builder)
}

// Drain the pipes even after hitting the display budget.
async fn capture(mut pipe: impl AsyncRead + Unpin) -> std::io::Result<String> {
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    let mut omitted = false;
    loop {
        let n = pipe.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        let keep = n.min(8192 - out.len());
        out.extend_from_slice(&buf[..keep]);
        omitted |= keep < n;
    }
    let mut text = String::from_utf8_lossy(&out).into_owned();
    if omitted {
        text.push_str("\n[truncated]")
    }
    Ok(text)
}

async fn execute(tree: &Path, suite: Suite, token: &CancellationToken) -> Result<Value> {
    let (program, args): (&str, &[&str]) = match suite {
        Suite::Node => ("node", &["--test"]),
        Suite::Rust => ("cargo", &["test", "--offline"]),
        Suite::Python => ("python3", &["-I", "-m", "unittest", "discover"]),
    };
    // Never look up a test runner in the worktree, or forward host tokens.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let paths = openbitfun_services_core::process_manager::platform_path_env()
        .or_else(|| std::env::var_os("PATH"));
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let paths = std::env::var_os("PATH");
    let paths = paths.context("test runner path unavailable")?;
    let directories = std::env::split_paths(&paths)
        .filter(|p| p.is_absolute() && !p.starts_with(tree))
        .collect::<Vec<_>>();
    let file = format!("{program}{}", std::env::consts::EXE_SUFFIX);
    let binary = directories
        .iter()
        .map(|p| p.join(&file))
        .find(|p| p.is_file())
        .context("test runner is not installed")?;
    let mut cmd = create_tokio_command(binary);
    cmd.current_dir(tree)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear()
        .env("PATH", std::env::join_paths(directories)?)
        .env("CI", "true");
    for key in [
        "HOME",
        "USERPROFILE",
        "SystemRoot",
        "TMPDIR",
        "TEMP",
        "TMP",
        "LANG",
    ] {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    ensure!(!token.is_cancelled(), "cancelled");
    let mut child = ProcessTreeChild::spawn(&mut cmd).await?;
    let stdout = child.take_stdout().context("no test output")?;
    let stderr = child.take_stderr().context("no test errors")?;
    let result = tokio::select! {
        _ = token.cancelled() => Err(anyhow!("tests cancelled")),
        _ = tokio::time::sleep(Duration::from_secs(120)) => Err(anyhow!("tests timed out")),
        result = async { tokio::try_join!(child.wait(), capture(stdout), capture(stderr)) } => result.map_err(Into::into),
    };
    child.terminate(Duration::from_millis(300)).await?;
    let (status, out, err) = result?;
    Ok(json!({"passed":status.success(),"exit_code":status.code(),"stdout":out,"stderr":err}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn test_suite_is_fixed_and_reports_actual_status() -> Result<()> {
        assert!(serde_json::from_value::<Tests>(json!({"command":"node --test; other"})).is_err());
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("sample.test.mjs");
        std::fs::write(&file, "import test from 'node:test'; test('ok',()=>{});")?;
        let cancel = CancellationToken::new();
        let success = execute(dir.path(), Suite::Node, &cancel).await?;
        assert_eq!(success["passed"], true, "{success}");
        std::fs::write(&file, "throw Error('check failed')")?;
        assert_eq!(
            execute(dir.path(), Suite::Node, &cancel).await?["passed"],
            false
        );
        cancel.cancel();
        assert!(execute(dir.path(), Suite::Node, &cancel).await.is_err());
        Ok(())
    }
}
