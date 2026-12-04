//! Compatibility re-export for skill DTOs and parsing.
//!
//! The provider-neutral owner lives in `openbitfun-agent-runtime`.

pub use obf_agent_runtime::host::skills::{
    render_loaded_skill_for_assistant, ModeSkillInfo, ModeSkillStateReason, SkillData, SkillInfo,
    SkillLocation, SkillParseError, SkillScanDiagnostic, SkillScanReport,
};
