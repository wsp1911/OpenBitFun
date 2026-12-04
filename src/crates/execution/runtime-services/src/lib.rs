//! Product-facing exports of the SDK runtime service registry.
pub use obf_agent_runtime::host::services::{
    backend_events, CapabilityAvailability, RuntimeServiceMarkerPort, RuntimeServices,
    RuntimeServicesBuilder, RuntimeServicesError, RuntimeServicesProvider, RuntimeServicesRegistry,
};

#[cfg(any(test, feature = "test-support"))]
pub use obf_agent_runtime::host::services::test_support;

#[cfg(test)]
mod runtime_services_contracts;
