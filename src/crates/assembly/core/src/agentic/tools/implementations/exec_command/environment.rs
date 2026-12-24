//! Host-provided local execution settings live only for one admitted turn.
//! Never mutate the host environment or serialize these values in a session.
use crate::util::errors::{OpenBitFunError, OpenBitFunResult};
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, LazyLock, Mutex},
};
use tool_runtime::exec_command::{exec_command_argv_for_isolated_shell, ExecCommandShellKind};

#[derive(Default)]
pub struct LocalCommandEnvironment {
    pub variables: HashMap<String, String>,
    pub remove: Vec<String>,
    /// For example, a private directory of executable wrappers.
    pub resources: Option<Box<dyn Send + Sync>>,
}

// A scheduled turn can be prepared while an earlier turn in the same
// session is still running. Never borrow that other turn's credentials.
type Turns = HashMap<String, Arc<LocalCommandEnvironment>>;
static LOCAL: LazyLock<Mutex<HashMap<String, Turns>>> = LazyLock::new(Default::default);

pub(crate) struct Binding(String, String);
impl Drop for Binding {
    fn drop(&mut self) {
        if let Ok(mut map) = LOCAL.lock() {
            if let Some(turns) = map.get_mut(&self.0) {
                turns.remove(&self.1);
                if turns.is_empty() {
                    map.remove(&self.0);
                }
            }
        }
    }
}
fn unavailable() -> OpenBitFunError {
    OpenBitFunError::tool("Local execution environment unavailable for this turn")
}

impl LocalCommandEnvironment {
    pub(crate) fn bind(self, session: &str, turn: &str) -> OpenBitFunResult<Binding> {
        let mut map = LOCAL.lock().map_err(|_| unavailable())?;
        if session.is_empty() || turn.is_empty() {
            return Err(unavailable());
        }
        let turns = map.entry(session.into()).or_default();
        if turns.contains_key(turn) {
            return Err(unavailable());
        }
        turns.insert(turn.into(), Arc::new(self));
        Ok(Binding(session.into(), turn.into()))
    }

    pub(super) fn prepare(
        &self,
        path: &Path,
        kind: ExecCommandShellKind,
        cmd: &str,
        env: &mut HashMap<String, String>,
    ) -> OpenBitFunResult<Vec<String>> {
        let mut argv = exec_command_argv_for_isolated_shell(
            path.to_string_lossy().into_owned(),
            kind.clone(),
            cmd,
        );
        #[cfg(unix)]
        {
            // Skip interactive configuration that might reset the host-provided PATH.
            if tool_runtime::exec_command::exec_command_pipeline_failure_policy(&kind) == "pipefail"
            {
                argv.splice(1..1, ["-o".into(), "pipefail".into()]);
            }
            if kind == ExecCommandShellKind::Zsh {
                argv.insert(1, "-f".into());
            }
            if kind == ExecCommandShellKind::Fish {
                argv.insert(1, "--no-config".into());
            }
            if !self.remove.is_empty() {
                let mut wrapper = vec!["/usr/bin/env".to_string()];
                for name in &self.remove {
                    wrapper.extend(["-u".into(), name.clone()]);
                }
                wrapper.extend(argv);
                argv = wrapper;
            }
        }
        #[cfg(not(unix))]
        if !self.remove.is_empty() {
            return Err(unavailable());
        }
        env.extend(self.variables.clone());
        Ok(argv)
    }
}

pub(super) fn lookup(
    session: Option<&str>,
    turn: Option<&str>,
) -> OpenBitFunResult<Option<Arc<LocalCommandEnvironment>>> {
    let Some(session) = session else {
        return Ok(None);
    };
    let map = LOCAL.lock().map_err(|_| unavailable())?;
    match map.get(session) {
        None => Ok(None),
        Some(turns) => turn
            .and_then(|id| turns.get(id))
            .cloned()
            .map(Some)
            .ok_or_else(unavailable),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn overlays_are_turn_scoped_and_independent() {
        let a = LocalCommandEnvironment::default()
            .bind("worker-a", "t")
            .unwrap();
        let _b = LocalCommandEnvironment::default()
            .bind("worker-b", "t")
            .unwrap();
        assert!(lookup(Some("worker-a"), Some("stale")).is_err());
        assert!(lookup(Some("ordinary"), Some("t")).unwrap().is_none());
        let other = LocalCommandEnvironment::default()
            .bind("worker-a", "other")
            .unwrap();
        assert!(LocalCommandEnvironment::default()
            .bind("worker-a", "other")
            .is_err());
        assert!(!Arc::ptr_eq(
            &lookup(Some("worker-a"), Some("t")).unwrap().unwrap(),
            &lookup(Some("worker-a"), Some("other")).unwrap().unwrap(),
        ));
        drop(a);
        assert!(lookup(Some("worker-a"), Some("t")).is_err());
        assert!(lookup(Some("worker-a"), Some("other")).unwrap().is_some());
        drop(other);
        assert!(lookup(Some("worker-a"), Some("t")).unwrap().is_none());
        assert!(lookup(Some("worker-b"), Some("t")).unwrap().is_some());
    }
}
