use openbitfun_device_superagent_host::DeviceSuperAgentRequest;

// @backend-command
pub async fn device_superagent_control(
    request: DeviceSuperAgentRequest,
) -> Result<serde_json::Value, String> {
    openbitfun_device_superagent_host::control(request).await
}
