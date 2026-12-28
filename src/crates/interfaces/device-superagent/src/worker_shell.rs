//! Construct one private, non-login shell environment per Worker execution turn.
//! No profile changes, persistent Git config edits or host PATH mutations.
use super::*;
use openbitfun_core::{
    service::git::execute_git_readonly_command as git,
    superagent::{LocalCommandEnvironment, WorkerGitHub, WorkerShell},
};
use threadport_webhooks::github::Account;

pub(super) enum Credentials<'a> {
    Connection(&'a github::Connection),
    #[cfg(test)]
    Fixture(&'a Path),
}
pub(super) struct Bot<'a> {
    pub account: Account,
    pub credentials: Credentials<'a>,
}

pub(super) fn repository_id(assignment: &engine::Assignment) -> Option<u64> {
    assignment
        .project
        .strip_prefix("github:")?
        .split_once(':')?
        .0
        .parse()
        .ok()
}

pub(super) fn branch(host: &InstanceHost, assignment: &engine::Assignment) -> String {
    format!(
        "superagent/{}/task-{}-{}",
        host.main_session(),
        assignment.ticket,
        assignment.generation
    )
}

pub(super) async fn checkout_slug(path: &str) -> Option<String> {
    let remote = git(path, &["remote", "get-url", "--push", "--all", "origin"])
        .await
        .ok()?;
    let slug = delivery::github_slug(remote.trim())?;
    let fetch = git(path, &["remote", "get-url", "--all", "origin"])
        .await
        .ok()?;
    if !delivery::github_slug(fetch.trim())?.eq_ignore_ascii_case(slug) {
        return None;
    }
    // A repository-local helper or header can silently switch the identity
    // used by Git. Refuse the binding without affecting local editing.
    let keys = git(
        path,
        &[
            "config",
            "--show-scope",
            "--includes",
            "--name-only",
            "--null",
            "--list",
        ],
    )
    .await
    .ok()?;
    let mut parts = keys.split_terminator('\0');
    while let Some(scope) = parts.next() {
        let key = parts.next()?.to_ascii_lowercase();
        if matches!(scope, "local" | "worktree")
            && (key.starts_with("credential.")
                || key.starts_with("http.") && key.ends_with("extraheader"))
        {
            return None;
        }
    }
    Some(slug.to_owned())
}

#[cfg(unix)]
async fn executable(path: &Path, body: &str) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    tokio::fs::write(path, body).await?;
    tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).await?;
    Ok(())
}

#[cfg(unix)]
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

#[cfg(unix)]
fn cli_script(cli: &Path, account: &Account, agent: bool) -> Result<String> {
    let program = quote(cli.to_str().context("invalid CLI path")?);
    let user = if agent {
        String::new()
    } else {
        format!(" --user {}", quote(&account.login))
    };
    // Resolve the selected account inside the shim. Repository commands and
    // tests do not inherit its token. Restore PATH before invoking gh-agent,
    // which may itself exec gh by name.
    Ok(format!(
        r#"#!/bin/sh
set -eu
PATH="$OBF_WORKER_SYSTEM_PATH"
export PATH
unset GH_TOKEN GITHUB_TOKEN
GH_TOKEN=$(unset GH_CONFIG_DIR; {program} auth token --hostname github.com{user} </dev/null) || exit 1
[ -n "$GH_TOKEN" ] || exit 1
export GH_TOKEN
[ "$(gh api user --jq .id </dev/null)" = "{}" ] || {{ echo "GitHub agent identity mismatch" >&2; exit 1; }}
exec gh "$@"
"#,
        account.id
    ))
}

pub(super) async fn prepare(
    host: &InstanceHost,
    assignment: &engine::Assignment,
    path: &Path,
    platform: Option<&dyn delivery::Platform>,
    queue: &Queue,
) -> Result<WorkerShell> {
    let (res, root) = host.verified_workspace(assignment).await?;
    ensure!(root == path, "worker directory mismatch");
    // An authorized execution turn gets the instance identity before cloning.
    // A GitHub inbox provides a default repository, never an access grant.
    let mut bot = platform.map(|gh| gh.bot());
    let hint = if res.baseline.is_some() {
        match checkout_slug(path.to_str().context("invalid workspace")?).await {
            Some(slug) => platform.and_then(|gh| {
                gh.repositories()
                    .iter()
                    .find(|r| r.full_name.eq_ignore_ascii_case(&slug))
            }),
            None => {
                bot = None;
                None
            }
        }
    } else {
        repository_id(assignment)
            .and_then(|id| platform?.repositories().iter().find(|r| r.id == id))
    };
    let dir = tempfile::Builder::new()
        .prefix("openbitfun-worker-")
        .tempdir()?;
    let root = dir.path();
    let mut environment = LocalCommandEnvironment::default();
    let vars = &mut environment.variables;
    let mut paths = Vec::new();
    #[cfg(target_os = "macos")]
    paths.extend([
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
    ]);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let base = openbitfun_services_core::process_manager::platform_path_env()
        .or_else(|| std::env::var_os("PATH"))
        .unwrap_or_default();
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let base = std::env::var_os("PATH").unwrap_or_default();
    paths.extend(std::env::split_paths(&base).filter(|p| p.is_absolute()));
    let join = |p: &[PathBuf]| -> Result<String> {
        std::env::join_paths(p)?
            .into_string()
            .map_err(|_| anyhow!("invalid executable path"))
    };
    vars.insert("OBF_WORKER_SYSTEM_PATH".into(), join(&paths)?);
    paths.insert(0, root.to_path_buf());
    vars.insert("PATH".into(), join(&paths)?);
    vars.insert(
        "GH_CONFIG_DIR".into(),
        root.join("gh-config").to_string_lossy().into_owned(),
    );
    vars.insert("GH_HOST".into(), "github.com".into());
    vars.insert("GH_PROMPT_DISABLED".into(), "1".into());
    vars.insert("GIT_CONFIG_NOSYSTEM".into(), "1".into());
    vars.insert(
        "GIT_CONFIG_GLOBAL".into(),
        root.join("gitconfig").to_string_lossy().into_owned(),
    );
    let mut config = String::from("[user]\n useConfigOnly = true\n[credential]\n helper =\n");
    for key in [
        "GH_TOKEN",
        "GITHUB_TOKEN",
        "GH_ENTERPRISE_TOKEN",
        "GITHUB_ENTERPRISE_TOKEN",
        "GH_REPO",
        "SUPERAGENT_REPOSITORY",
        "SUPERAGENT_BRANCH",
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG",
        "GIT_ASKPASS",
        "SSH_ASKPASS",
        "GIT_SSH_COMMAND",
        "BASH_ENV",
        "ENV",
        "CDPATH",
        "ZDOTDIR",
    ] {
        #[cfg(unix)]
        environment.remove.push(key.into());
        #[cfg(not(unix))]
        if std::env::var_os(key).is_some() {
            vars.insert(key.into(), String::new());
        }
    }
    let mut github = None;
    let (login, email) = if let Some(bot) = bot {
        let login = bot.account.login.clone();
        let email = format!("{}+{}@users.noreply.github.com", bot.account.id, login);
        let mut binding = WorkerGitHub {
            repository: hint.map(|r| r.full_name.clone()),
            account: login.clone(),
            branch: branch(host, assignment),
            base: hint.map(|r| r.default_branch.clone()),
        };
        activity::register(queue, assignment, &mut binding).await?;
        environment.remove.retain(|key| key != "SUPERAGENT_BRANCH");
        vars.insert("SUPERAGENT_BRANCH".into(), binding.branch.clone());
        if let Some(repo) = &binding.repository {
            environment
                .remove
                .retain(|key| key != "SUPERAGENT_REPOSITORY");
            vars.insert("SUPERAGENT_REPOSITORY".into(), repo.clone());
        }
        github = Some(binding);
        config.push_str("[credential \"https://github.com\"]\n helper = !gh auth git-credential\n[url \"https://github.com/\"]\n insteadOf = git@github.com:\n insteadOf = ssh://git@github.com/\n");
        match bot.credentials {
            Credentials::Connection(conn) => {
                #[cfg(unix)]
                if conn.source != github::Source::Token {
                    let agent = conn.source == github::Source::Agent;
                    let program = if agent {
                        github::agent_path().context("gh-agent unavailable")?
                    } else {
                        github::gh_path()
                    };
                    executable(
                        &root.join("gh"),
                        &cli_script(&program, &bot.account, agent)?,
                    )
                    .await?;
                } else {
                    environment.remove.retain(|k| k != "GH_TOKEN");
                    vars.insert("GH_TOKEN".into(), conn.token.clone());
                }
                #[cfg(not(unix))]
                vars.insert("GH_TOKEN".into(), conn.token.clone());
            }
            #[cfg(test)]
            Credentials::Fixture(bare) => {
                vars.insert("GIT_ALLOW_PROTOCOL".into(), "file".into());
                config.push_str(&format!(
                    "[url \"{}\"]\n insteadOf = https://github.com/fixture/sample.git\n",
                    bare.display()
                ));
                #[cfg(unix)]
                executable(&root.join("gh"),"#!/bin/sh\n[ \"$1 $2\" = 'pr create' ] || exit 1\necho https://github.com/fixture/sample/pull/9\n").await?;
            }
        }
        (login, email)
    } else {
        // Do not fall through to the operator's SSH agent on an unbound origin.
        environment.remove.retain(|key| key != "GIT_SSH_COMMAND");
        vars.insert("GIT_SSH_COMMAND".into(), "false".into());
        #[cfg(unix)]
        executable(
            &root.join("gh"),
            "#!/bin/sh\necho 'No GitHub identity configured for this Worker' >&2\nexit 1\n",
        )
        .await?;
        ("SuperAgent".into(), "superagent@localhost".into())
    };
    for role in ["AUTHOR", "COMMITTER"] {
        vars.insert(format!("GIT_{role}_NAME"), login.clone());
        vars.insert(format!("GIT_{role}_EMAIL"), email.clone());
    }
    tokio::fs::write(root.join("gitconfig"), config).await?;
    environment.resources = Some(Box::new(dir));
    Ok(WorkerShell {
        environment,
        github,
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use openbitfun_services_core::process_manager::create_tokio_command;

    #[tokio::test]
    async fn agent_wrapper_preserves_stdin_and_refuses_wrong_identity() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let cli = tmp.path().join("agent's gh");
        executable(&cli,"#!/bin/sh\n[ \"$1 $2\" = 'auth token' ] && [ -z \"$GH_TOKEN$GH_CONFIG_DIR\" ] && echo fixture").await?;
        executable(
            &tmp.path().join("gh"),
            r#"#!/bin/sh
[ "$GH_TOKEN" = fixture ] || exit 2
if [ "$1" = api ]; then echo 999; else cat; fi
"#,
        )
        .await?;
        let shim = tmp.path().join("worker-gh");
        for id in [999, 1000] {
            executable(
                &shim,
                &cli_script(
                    &cli,
                    &Account {
                        id,
                        login: "bot".into(),
                    },
                    true,
                )?,
            )
            .await?;
            let out = create_tokio_command("/bin/sh")
                .args([
                    "-c",
                    "echo request | \"$1\" auth git-credential get",
                    "test",
                ])
                .arg(&shim)
                .env(
                    "OBF_WORKER_SYSTEM_PATH",
                    std::env::join_paths([tmp.path(), Path::new("/bin")])?,
                )
                .env("GH_TOKEN", "personal")
                .env("GH_CONFIG_DIR", tmp.path())
                .output()
                .await?;
            assert_eq!(out.status.success(), id == 999);
            if id == 999 {
                assert_eq!(out.stdout, b"request\n");
            }
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires a configured gh-agent and the expected numeric GitHub account ID"]
    async fn check_agent_identity_read_only() -> Result<()> {
        let id = std::env::var("OBF_EXPECTED_AGENT_ID")?.parse()?;
        let tmp = tempfile::tempdir()?;
        let shim = tmp.path().join("gh");
        let cli = github::agent_path().context("gh-agent unavailable")?;
        executable(
            &shim,
            &cli_script(
                &cli,
                &Account {
                    id,
                    login: String::new(),
                },
                true,
            )?,
        )
        .await?;
        let out = create_tokio_command(&shim)
            .args(["api", "user", "--jq", ".id"])
            .env("GH_CONFIG_DIR", tmp.path().join("config"))
            .env(
                "OBF_WORKER_SYSTEM_PATH",
                std::env::var_os("PATH").unwrap_or_default(),
            )
            .env("GH_PROMPT_DISABLED", "1")
            .output()
            .await?;
        ensure!(
            out.status.success() && String::from_utf8(out.stdout)?.trim() == id.to_string(),
            "unexpected gh-agent identity"
        );
        Ok(())
    }
}
