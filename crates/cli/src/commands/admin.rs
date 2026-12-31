use std::net::SocketAddr;
use std::time::Duration;

use baybo_gateway::AdminToken;
use reqwest::{Method, StatusCode};
use serde::de::DeserializeOwned;

use crate::context::CommandContext;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);

pub(super) async fn request<T: DeserializeOwned>(
    ctx: &CommandContext,
    address: SocketAddr,
    method: Method,
    path: &str,
) -> Result<T, String> {
    let unavailable = |reason: &str| format!("cannot ask the gateway at {address}: {reason}");
    let vault = ctx
        .secret_vault
        .as_ref()
        .ok_or_else(|| unavailable("the workspace's secret vault is unavailable"))?;
    let token = AdminToken::new(vault.clone())
        .get()
        .await
        .map_err(|e| unavailable(&e.to_string()))?
        .ok_or_else(|| unavailable("the vault holds no admin token"))?;
    let client = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| unavailable(&e.to_string()))?;
    let response = client
        .request(method, format!("http://{address}{path}"))
        .bearer_auth(token)
        .send()
        .await
        .map_err(|e| {
            let reason = if e.is_timeout() {
                format!("no answer within {REQUEST_TIMEOUT:?}")
            } else if e.is_connect() {
                "nothing accepted the connection".to_owned()
            } else {
                e.to_string()
            };
            format!("gateway not reachable at {address}: {reason}")
        })?;
    let status = response.status();
    if status == StatusCode::UNAUTHORIZED {
        return Err(format!(
            "the gateway at {address} refused the vault's admin token (does it serve another workspace?)"
        ));
    }
    if !status.is_success() {
        return Err(format!("the gateway at {address} answered {status}"));
    }
    response
        .json()
        .await
        .map_err(|e| format!("the gateway at {address} sent an unreadable response: {e}"))
}
