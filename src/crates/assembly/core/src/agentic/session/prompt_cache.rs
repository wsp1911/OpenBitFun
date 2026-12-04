//! Prompt cache compatibility facade.
//!
//! `openbitfun-agent-runtime` owns prompt-cache identities, policy, DTOs, and
//! in-memory runtime store. Core keeps this module for old import paths and
//! concrete session persistence wiring.

pub use obf_agent_runtime::host::prompt_cache::*;
