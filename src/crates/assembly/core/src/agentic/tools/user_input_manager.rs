//! Compatibility facade for user-question waiting channels.

pub use obf_agent_runtime::host::user_questions::{
    get_user_input_manager, UserInputManager, UserInputResponse, USER_INPUT_MANAGER,
};
