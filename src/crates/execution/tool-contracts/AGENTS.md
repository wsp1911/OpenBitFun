# tool-contracts Agent Guide

Scope: this guide applies to `src/crates/execution/tool-contracts`.

This crate exposes the published `obf_agent_runtime::host::tools` API to product callers.
Maintain shared implementations in OpenBitFun-SDK. Product tests here exercise
the compatibility exports against the version in the workspace lockfile.

## Guardrails

- Do not depend on `openbitfun-core`, concrete service crates,
  `tool-provider-groups`, app crates, Tauri, Git, MCP, network clients, or CLI
  UI dependencies.
- The published SDK owns provider-neutral tool DTOs, validation/restriction facts,
  path and artifact contracts, pure manifest/catalog/exposure helpers, result
  presentation policy, deterministic admission policy, portable tool context
  facts, runtime restriction policy shaping, and provider-neutral MCP / ACP
  external-agent tool bridge naming, validation, result, and presentation
  contracts.
- The published SDK owns generic provider contracts, containers, materialization,
  and registry assembly. Concrete tool construction and product runtime
  registration stay outside this crate until a reviewed owner move proves
  behavior equivalence.
- Do not move `ToolUseContext`, concrete tools, workspace services, cancellation
  tokens, code-review read receipt storage, tool-result filesystem writes,
  state update side effects, snapshot decoration, collapsed unlock state,
  product registry snapshot access, or concrete `GetToolSpecTool` execution
  here without an owner design and equivalence tests.
- Provider-specific wire serialization belongs in AI adapters, not in these
  provider-neutral contracts.
- MCP transport/client lifecycle and protocol result-content rendering stay in
  `services-integrations`; the SDK supplies the model/tool bridge contract.
- ACP protocol/client lifecycle stays in `openbitfun-acp`; the SDK supplies the
  external-agent tool bridge contract.
- Keep `default = []`. ACP and MCP bridges, Computer Use contracts, and element
  tokens are independent capability slices; do not combine them into a
  `full` or compatibility feature.

## Verification

```bash
cargo test --locked -p openbitfun-agent-tools --no-default-features
cargo test --locked -p openbitfun-agent-tools --no-default-features --features acp-bridge --test tool_contracts acp_external_agent_bridge_preserves_tool_contract
cargo test --locked -p openbitfun-agent-tools --no-default-features --features mcp-bridge --test tool_contracts mcp_tool_bridge
node scripts/test-computer-use-context.mjs
cargo check --locked -p openbitfun-agent-tools --features element-token
node scripts/check-core-boundaries.mjs
```
