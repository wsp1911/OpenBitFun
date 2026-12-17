use openbitfun_device_agent::DeviceAgentRequest;

// @backend-command
pub async fn device_agent_control(
    request: DeviceAgentRequest,
) -> Result<serde_json::Value, String> {
    openbitfun_device_agent::control(request).await
}
