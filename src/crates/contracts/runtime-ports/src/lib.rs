//! Thin runtime ports for boundaries that currently cross service and agentic
//! concrete implementations.
//!
//! This crate intentionally contains only DTOs and traits. It must not depend
//! on concrete managers, platform adapters, `openbitfun-core`, or app crates.

#[cfg(feature = "agent-api")]
pub use openbitfun_core_types::{
    SessionExecutionTarget, SessionExecutionTargetKind, SessionExecutionTargetRequest,
    SessionUsageReport, WorktreeError, WorktreeErrorCode, WorktreeLifecycle, WorktreeSettings,
    WorktreeSummary,
};

#[cfg(feature = "workspace-ports")]
pub use local_workspace_snapshot::{
    LocalWorkspaceSnapshotFileDiffStats, LocalWorkspaceSnapshotFileRequest,
    LocalWorkspaceSnapshotPort, LocalWorkspaceSnapshotSessionRequest, LocalWorkspaceSnapshotStats,
    LocalWorkspaceSnapshotTurnRequest,
};
#[cfg(feature = "workspace-ports")]
use obf_agent_core::ports as local_workspace_snapshot;
#[cfg(feature = "permission")]
use obf_agent_core::ports as permission;
#[cfg(feature = "plugin-runtime")]
use obf_agent_core::ports as plugin;
#[cfg(feature = "product-search")]
use obf_agent_core::ports as product_search;
#[cfg(feature = "ptc-runtime")]
use obf_agent_core::ports as ptc_tool;
#[cfg(feature = "script-tool-runtime")]
use obf_agent_core::ports as script_tool;
#[cfg(feature = "hook-function-runtime")]
pub use obf_agent_core::ports::{
    HookFunctionAfterOutput, HookFunctionAfterRequest, HookFunctionAfterResult,
    HookFunctionAvailability, HookFunctionBeforeRequest, HookFunctionBeforeResult,
    HookFunctionCancelRequest, HookFunctionCancelResult, HookFunctionConfigContribution,
    HookFunctionConfigContributor, HookFunctionContributorOutcome, HookFunctionDiagnostic,
    HookFunctionDiagnosticSeverity, HookFunctionDisposeRequest, HookFunctionDisposeResult,
    HookFunctionGeneration, HookFunctionHookKind, HookFunctionPluginDeclaration,
    HookFunctionPluginIdentity, HookFunctionRegistrationBatch, HookFunctionRegistrationSink,
    HookFunctionReverseAsk, HookFunctionReverseMetadata, HookFunctionReverseReply,
    HookFunctionReverseSink, HookFunctionRuntime, HookFunctionStartRequest,
    HookFunctionToolAttachment, HookFunctionToolContext, HookFunctionToolRegistration,
    HookFunctionToolRequest, HookFunctionToolResult,
};
#[cfg(any(feature = "permission", feature = "agent-api"))]
pub use obf_agent_core::ports::{
    InterruptedCall, NativeToolRecovery, ToolReconciliation, ToolRecovery, NATIVE_TOOL_RECOVERY_KEY,
};
#[cfg(feature = "web-search-port")]
pub use obf_agent_core::ports::{
    WebSearchError, WebSearchErrorKind, WebSearchProvider, WebSearchProviderId, WebSearchRequest,
    WebSearchResponse, WebSearchResult,
};
#[cfg(feature = "product-search")]
pub use openbitfun_core_types::product_search::{
    SessionContentSearchRequest, SessionContentSearchResponse,
};
#[cfg(feature = "permission")]
pub use openbitfun_permission_contracts::{
    deserialize_optional_permission_mode, resolve_child_permission_policy, resolve_permission_mode,
    resolve_permission_policy, wildcard_matches, ChildPermissionPolicyLayers,
    PermissionApprovalConfig, PermissionApprovalModelKind, PermissionApprovalOnAsk,
    PermissionApprovalOnError, PermissionApprovalStrategy, PermissionAuditEvent,
    PermissionAuditRecord, PermissionConstraintLayer, PermissionDelegationContext,
    PermissionEffect, PermissionEvaluator, PermissionGrant, PermissionGrantKey,
    PermissionInteractionConfig, PermissionMode, PermissionModeLayers, PermissionModeSource,
    PermissionPolicyConfig, PermissionPolicyLayers, PermissionPolicyPreset, PermissionReply,
    PermissionReplySource, PermissionRequest, PermissionRequestEvent, PermissionRequestSource,
    PermissionRequestSourceKind, PermissionResourceCaseSensitivity, PermissionRule,
    PermissionRuleset, PermissionRuntimeCeiling, PermissionRuntimeCeilingValidationError,
    ResolvedPermissionMode, ResolvedPermissionPolicy, ToolPermissionConfig,
};
#[cfg(feature = "permission")]
pub use permission::{
    PermissionAuditStorePort, PermissionDecision, PermissionDecisionDelegation,
    PermissionDecisionInput, PermissionDecisionOutcome, PermissionDecisionPort,
    PermissionDecisionToolCall, PermissionGrantStorePort, PermissionReasonCode,
    PermissionReplyStorePort, PermissionRiskClass,
};
#[cfg(feature = "plugin-runtime")]
pub use plugin::{
    validate_plugin_dispatch_response, validate_plugin_runtime_read_response,
    DisabledPluginRuntimeClient, ExtensionCapabilityAvailability, PermissionPromptDenyState,
    PermissionPromptDescriptor, PermissionPromptEffectKind, PluginArtifactRef, PluginAuditRef,
    PluginCapabilityRef, PluginConfigValidationIssue, PluginConfigValidationState,
    PluginConfigValidationStatus, PluginDataClassification, PluginDiagnostic,
    PluginDiagnosticDetail, PluginDiagnosticSeverity, PluginDispatchEnvelope,
    PluginEffectCandidate, PluginEffectCandidatePayload, PluginHostLifecyclePhase,
    PluginManifestRef, PluginOwnerKind, PluginOwnerRef, PluginPayloadRedaction, PluginPayloadRef,
    PluginPermissionGate, PluginQuarantineClearCondition, PluginQuarantineReason,
    PluginQuarantineScope, PluginQuarantineState, PluginResponseEnvelope, PluginRiskLevel,
    PluginRollbackMode, PluginRollbackPolicy, PluginRuntimeAvailability, PluginRuntimeBinding,
    PluginRuntimeClient, PluginRuntimeEpochs, PluginRuntimeReadRequest, PluginRuntimeReadResponse,
    PluginRuntimeUnavailableReason, PluginSourceKind, PluginSourceRef, PluginStatusKind,
    PluginStatusSnapshot, PluginTargetRef, PluginTrustLevel, ProjectionOnlyPluginRuntimeClient,
};
#[cfg(feature = "product-search")]
pub use product_search::ProductSearchPort;
#[cfg(feature = "ptc-runtime")]
pub use ptc_tool::{
    PtcExecutionRequest, PtcExecutionResponse, PtcNestedToolCall, PtcRuntime,
    PtcRuntimeAvailability, PtcSearchToolsRequest, PtcToolBinding, PtcToolCallHandler,
    PtcToolSpecRequest,
};
#[cfg(feature = "script-tool-runtime")]
pub use script_tool::{
    ScriptToolDescriptor, ScriptToolExpectedExport, ScriptToolInvokeRequest,
    ScriptToolInvokeResponse, ScriptToolLoadRequest, ScriptToolLoadResponse, ScriptToolRuntime,
    ScriptToolRuntimeAvailability,
};

pub use obf_agent_core::ports::{
    AgentSubmissionSource, ConfigReadPort, DelegationPolicy, DelegationScope, DialogTriggerSource,
    DynamicToolDescriptor, DynamicToolProvider, ExecTerminalSize, PortError, PortErrorKind,
    PortResult, RelatedPath, RuntimeServiceCapability, RuntimeServicePort, SubagentContextMode,
    ToolDecorator,
};

#[cfg(feature = "tool-runtime-handles")]
pub use obf_agent_core::ports::ToolRuntimeHandles;
#[cfg(feature = "agent-api")]
pub use obf_agent_core::ports::{
    agent_workspace_references_from_metadata, put_agent_workspace_references,
    resolve_dialog_submit_queue_action, should_skip_agent_session_reply,
    should_suppress_agent_session_cancelled_reply, validate_thread_goal_objective,
    AgentBackgroundResultRequest, AgentContextReloadPort, AgentContextReloadRequest,
    AgentContextReloadTarget, AgentDialogPrependedReminder, AgentDialogSteerRequest,
    AgentDialogTurnExecution, AgentDialogTurnPort, AgentDialogTurnRecoveryOutcome,
    AgentDialogTurnRecoveryRequest, AgentDialogTurnRequest, AgentInputAttachment,
    AgentInteractionResponsePort, AgentLifecycleDeliveryPort, AgentLocalCommandTurnPort,
    AgentLocalCommandTurnRecordRequest, AgentLocalCommandTurnRecordResult,
    AgentMessageWorkspaceReferencesRequest, AgentModeCatalogEntry, AgentModeCatalogPort,
    AgentModeCatalogQuery, AgentSessionArchiveRequest, AgentSessionArchiveStateRequest,
    AgentSessionClosePort, AgentSessionCompactionPort, AgentSessionCompactionRequest,
    AgentSessionCompactionResult, AgentSessionComposerUpdate, AgentSessionCreateRequest,
    AgentSessionCreateResult, AgentSessionDeleteRequest, AgentSessionForkAtTurnRequest,
    AgentSessionForkBeforeTurnRequest, AgentSessionForkPort, AgentSessionForkRequest,
    AgentSessionForkResult, AgentSessionLifecycleStatus, AgentSessionLineageCancellationRequest,
    AgentSessionLineageEntry, AgentSessionLineageInspection, AgentSessionLineagePort,
    AgentSessionLineageRequest, AgentSessionLineageSnapshot, AgentSessionLineageTranscriptRequest,
    AgentSessionListRequest, AgentSessionManagementPort, AgentSessionModePort,
    AgentSessionModeUpdateRequest, AgentSessionModelPort, AgentSessionModelSelection,
    AgentSessionModelSelectionUpdateRequest, AgentSessionModelTargetSelection,
    AgentSessionModelUpdateRequest, AgentSessionReleaseRequest, AgentSessionRenameRequest,
    AgentSessionReplyRoute, AgentSessionRevertPort, AgentSessionRevertRequest,
    AgentSessionRevertResult, AgentSessionRollbackToTurnOutcome, AgentSessionRollbackToTurnRequest,
    AgentSessionSummary, AgentSessionUsagePort, AgentSessionUsageRequest,
    AgentSessionWorkspaceBinding, AgentSessionWorkspaceLocation, AgentSessionWorkspaceRequest,
    AgentSubmissionPort, AgentSubmissionRequest, AgentSubmissionResult,
    AgentThreadGoalCreateRequest, AgentThreadGoalDeliveryKind, AgentThreadGoalDeliveryRequest,
    AgentThreadGoalGetRequest, AgentThreadGoalManagementPort, AgentThreadGoalUpdateStatusRequest,
    AgentTransientSessionDiscardRequest, AgentTurnCancellationPort, AgentTurnCancellationRequest,
    AgentTurnCancellationResult, AgentTurnInterruptionRequest, AgentTurnInterruptionResult,
    AgentTurnSettlementPort, AgentTurnSettlementRequest, AgentTurnSettlementResult,
    AgentTurnSettlementStatus, AgentUserAnswersRequest, AgentUserShellCommandPort,
    AgentUserShellCommandRequest, AgentUserShellCommandResult, AgentWorkspaceCatalogEntry,
    AgentWorkspaceCatalogPort, AgentWorkspaceReference, AgentWorkspaceReferenceKind,
    AgentWorkspaceReferencePort, AgentWorkspaceReferenceSearchEntry,
    AgentWorkspaceReferenceSearchRequest, AgentWorkspaceReferenceSearchResult,
    AgentWorkspaceReferenceSourceRange, AgentWorkspaceRemoteInfo, BlankSessionPreference,
    CompressionContract, CompressionContractItem, DialogQueuePriority, DialogRoundInjectionSource,
    DialogSessionStateFact, DialogSteerOutcome, DialogSubmissionPolicy, DialogSubmitOutcome,
    DialogSubmitQueueAction, DialogSubmitQueueFacts, DialogTurnOutcomeKind,
    RemoteControlSessionState, RemoteControlStatePort, RemoteControlStateRequest,
    RemoteControlStateSnapshot, RoundInjection, RoundInjectionExecutionPolicy, RoundInjectionKind,
    RoundInjectionTarget, RoundInjectionToolPreemption, SessionTranscript, SessionTranscriptReader,
    SessionTranscriptRequest, SetThreadGoalResult, ThreadGoal, ThreadGoalContinuationPlan,
    ThreadGoalStatus, ThreadGoalToolResponse, TranscriptContent, TranscriptMessage,
    TranscriptToolCall, AGENT_WORKSPACE_REFERENCES_METADATA_KEY, CONTINUE_PARTIAL_TEXT_KEY,
    GOAL_MODE_METADATA_KEY, MAX_AGENT_WORKSPACE_REFERENCES_PER_TURN, MAX_CONTEXT_SUMMARY_CHARS,
    MAX_GOAL_CONTINUATIONS, MAX_THREAD_GOAL_AUTO_CONTINUATIONS, MAX_THREAD_GOAL_OBJECTIVE_CHARS,
    OUTPUT_RETRIES_CONTEXT_KEY, OUTPUT_SCHEMA_CONTEXT_KEY, THREAD_GOAL_METADATA_KEY,
};
pub use obf_agent_core::ports::{
    ClockPort, FileSystemPort, McpCatalogPort, NetworkPort, RemoteCapabilityPort,
    RemoteConnectionPort, WorkspacePort,
};
#[cfg(feature = "git-port")]
pub use obf_agent_core::ports::{
    GitPort, WorkspaceDiffContent, WorkspaceDiffFile, WorkspaceDiffFileStatus,
    WorkspaceDiffSnapshot,
};
#[cfg(feature = "remote-workspace-ports")]
pub use obf_agent_core::ports::{
    RemoteAssistantWorkspaceFacts, RemoteFileChunkRange, RemoteInitialSyncRuntimeHost,
    RemoteProjectionPort, RemoteRecentWorkspaceFacts, RemoteSessionAttachment,
    RemoteSessionMetadata, RemoteSessionWorkspaceIdentity, RemoteStoredAttachment,
    RemoteWorkspaceFacts, RemoteWorkspaceFileChunk, RemoteWorkspaceFileContent,
    RemoteWorkspaceFileInfo, RemoteWorkspaceFileRuntimeHost, RemoteWorkspaceKind,
    RemoteWorkspacePort, RemoteWorkspaceRuntimeHost, RemoteWorkspaceUpdate,
};
#[cfg(feature = "remote-exec-port")]
pub use obf_agent_core::ports::{
    RemoteExecCommandRequest, RemoteExecCommandResponse, RemoteExecControlAction,
    RemoteExecControlOrigin, RemoteExecControlRequest, RemoteExecLifecycleSink,
    RemoteExecOneShotCommandRequest, RemoteExecOneShotCommandResponse, RemoteExecOutputSink,
    RemoteExecPort, RemoteExecProcessLifecycleEvent, RemoteExecProcessLifecycleStatus,
    RemoteExecSessionCompletion, RemoteExecSessionCompletionSource,
    RemoteExecSessionCompletionStatus, RemoteExecStreamingOutputSink, RemoteSendStdinRequest,
    RemoteWriteStdinRequest,
};
#[cfg(feature = "runtime-event-port")]
pub use obf_agent_core::ports::{RuntimeEventEnvelope, RuntimeEventSink, RuntimeEventType};
#[cfg(feature = "workspace-ports")]
pub use obf_agent_core::ports::{
    SessionStorageKind, SessionStoragePathRequest, SessionStoragePathResolution, SessionStorePort,
    SessionTurnLoadRequest, SessionTurnLoadTiming, SessionTurnWindowRequest,
    SessionViewRestoreRequest, SessionViewRestoreTiming, WorkspaceCommandOptions,
    WorkspaceCommandResult, WorkspaceDirEntry, WorkspaceFileSystem, WorkspaceMetadata,
    WorkspacePathKind, WorkspaceReadHandle, WorkspaceReader, WorkspaceServices, WorkspaceShell,
    WorkspaceWriteHandle, WorkspaceWriter,
};
#[cfg(feature = "terminal-port")]
pub use obf_agent_core::ports::{
    TerminalExecCommandRequest, TerminalExecCommandResponse, TerminalExecControlAction,
    TerminalExecControlOrigin, TerminalExecControlRequest, TerminalExecLifecycleSink,
    TerminalExecOutputSink, TerminalExecProcessLifecycleEvent, TerminalExecProcessLifecycleStatus,
    TerminalExecSessionCompletion, TerminalExecSessionCompletionSource,
    TerminalExecSessionCompletionStatus, TerminalExecStreamingOutputSink, TerminalPort,
    TerminalSendStdinRequest, TerminalWriteStdinRequest,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_error_display_keeps_kind_and_message() {
        let error = PortError::new(PortErrorKind::NotAvailable, "coordinator missing");

        assert_eq!(
            error.to_string(),
            "NotAvailable: coordinator missing".to_string()
        );
    }

    #[test]
    fn dialog_trigger_source_reuses_agent_submission_source_contract() {
        let json = serde_json::to_value(DialogTriggerSource::Cli)
            .expect("serialize dialog trigger source");

        assert_eq!(json, serde_json::json!("cli"));

        let sdk_host = serde_json::to_value(DialogTriggerSource::SdkHost)
            .expect("serialize SDK Host trigger source");
        assert_eq!(sdk_host, serde_json::json!("sdk_host"));
    }

    #[test]
    fn related_path_serializes_as_request_context_fact() {
        let related = RelatedPath {
            path: "/workspace/shared".to_string(),
            description: Some("shared fixtures".to_string()),
        };

        let json = serde_json::to_value(related).expect("serialize related path");

        assert_eq!(json["path"], "/workspace/shared");
        assert_eq!(json["description"], "shared fixtures");
        assert!(json.get("related_path").is_none());
    }

    #[test]
    fn dynamic_tool_descriptor_serializes_current_wire_shape() {
        let descriptor = DynamicToolDescriptor {
            name: "external_search".to_string(),
            description: "Search external docs".to_string(),
            input_schema: serde_json::json!({ "type": "object" }),
            provider_id: Some("provider-a".to_string()),
        };

        let json = serde_json::to_value(descriptor).expect("serialize descriptor");

        assert_eq!(json["name"], "external_search");
        assert_eq!(json["description"], "Search external docs");
        assert_eq!(json["inputSchema"]["type"], "object");
        assert_eq!(json["providerId"], "provider-a");
        assert!(json.get("provider_id").is_none());
    }

    #[test]
    fn subagent_context_mode_preserves_fork_wire_value() {
        assert_eq!(SubagentContextMode::default(), SubagentContextMode::Fresh);
        assert_eq!(SubagentContextMode::Fresh.as_str(), "fresh");
        assert_eq!(SubagentContextMode::Fork.as_str(), "fork");

        let json = serde_json::to_value(SubagentContextMode::Fork)
            .expect("serialize subagent context mode");

        assert_eq!(json, serde_json::json!("fork"));
    }

    #[test]
    fn delegation_policy_child_blocks_recursive_spawn_without_losing_depth() {
        let top_level = DelegationPolicy::top_level();
        assert!(top_level.allow_subagent_spawn);
        assert_eq!(top_level.nesting_depth, 0);

        let child = top_level.spawn_child();

        assert!(!child.allow_subagent_spawn);
        assert_eq!(child.nesting_depth, 1);
        assert_eq!(child.spawn_child().nesting_depth, 2);
    }

    #[test]
    fn swarm_delegation_allows_only_planners_to_recurse() {
        let root = DelegationPolicy::swarm_root();
        let planner = root.spawn_child_for("SwarmPlanner");
        let worker = root.spawn_child_for("SwarmWorker");

        assert!(planner.allow_subagent_spawn);
        assert_eq!(planner.nesting_depth, 1);
        assert_eq!(planner.scope, DelegationScope::Swarm);
        assert!(!worker.allow_subagent_spawn);
        assert_eq!(worker.nesting_depth, 1);
    }

    #[test]
    fn dynamic_tool_descriptor_omits_missing_provider_id() {
        let descriptor = DynamicToolDescriptor {
            name: "local_tool".to_string(),
            description: "Local tool".to_string(),
            input_schema: serde_json::json!({ "type": "object" }),
            provider_id: None,
        };

        let json = serde_json::to_value(descriptor).expect("serialize descriptor");

        assert!(json.get("providerId").is_none());
    }
}

#[cfg(feature = "agent-api")]
pub use obf_agent_core::ports::{
    DialogQueueAction, DialogQueueItem, DialogQueueMessage, DialogQueueRequest,
    DialogQueueSnapshot, DialogQueueStatus, DialogQueueSteeringDisplay,
};
