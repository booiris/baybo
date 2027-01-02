//! Admin surface (TCP + bearer token). Hosts config/status/turns/cron/
//! traces/skills/tools/llm, a read-only channel list, and the web chat
//! REST surface.

pub mod agents;
pub mod analytics;
pub mod channels;
pub mod chat;
pub mod config;
pub mod cron;
pub mod deck;
pub mod llm;
pub mod logs;
pub mod mobile;
pub mod project_team;
pub mod projects;
pub mod push;
pub mod skills;
pub mod status;
pub mod super_agent;
pub mod tools;
pub mod traces;
pub mod turns;

use axum::Router;
use baybo_model::{LlmEntryName, LlmPin};
use utoipa::OpenApi;
use utoipa::openapi::OpenApi as OpenApiDoc;
use utoipa_axum::router::OpenApiRouter;

use crate::api::openapi;
use crate::server::AdminState;
use crate::{GatewayError, Result};

pub(crate) fn validate_llm_pin(
    state: &AdminState,
    llm: Option<&str>,
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<LlmPin> {
    let entry = llm
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(LlmEntryName::from);
    state
        .llm_pool
        .read()
        .validate_pin(entry, model, effort)
        .map_err(GatewayError::BadRequest)
}

/// Minimal top-level OpenAPI descriptor. Concrete paths and component
/// schemas are folded in by merging the `OpenApiRouter` output from
/// each submodule.
#[derive(OpenApi)]
#[openapi(
    info(
        title = "Baybo Admin API",
        description = "TCP + bearer-token surface: config, turns, cron, traces, skills, tools, channels, LLM."
    ),
    tags(
        (name = "status", description = "Gateway process status"),
        (name = "config", description = "Read and mutate on-disk BayboConfig"),
        (name = "turns", description = "Agent turn tracking"),
        (name = "jobs", description = "In-flight background jobs"),
        (name = "cron", description = "Scheduled prompts / tool calls"),
        (name = "traces", description = "Per-session trace export"),
        (name = "analytics", description = "Aggregated cost / session activity dashboards"),
        (name = "skills", description = "Registered skills"),
        (name = "tools", description = "Registered tool manifests"),
        (name = "channels", description = "Registered channel plugins"),
        (name = "chat", description = "Web and device chat sessions"),
        (name = "super-agent", description = "Owner input receipts and work control"),
        (name = "push", description = "Direct-mode device push registration"),
        (name = "mobile", description = "Paired devices' live legs and direct carriers"),
        (name = "llm", description = "Configured LLM provider"),
        (name = "logs", description = "Recent tracing events (in-memory ring buffer)"),
        (name = "agents", description = "User-managed agent profiles (chat personas)"),
        (name = "deck", description = "Agent-authored live cards (docs/modules/deck.md)"),
    )
)]
pub struct AdminApiDoc;

/// Build the admin v1 router together with its OpenAPI document.
///
/// Returns an axum `Router` already carrying `/v1/*` paths (including a
/// `/v1/openapi.json` endpoint that serves `spec`) plus the same
/// `OpenApi` document. The caller only has to wire state and auth
/// middleware — no external `nest("/v1", …)` required.
pub fn v1_router_and_spec() -> (Router<AdminState>, OpenApiDoc) {
    let v1 = OpenApiRouter::new()
        .merge(status::routes())
        .merge(config::routes())
        .merge(turns::routes())
        .merge(cron::routes())
        .merge(traces::routes())
        .merge(analytics::routes())
        .merge(skills::routes())
        .merge(tools::routes())
        .merge(channels::routes())
        .merge(chat::routes())
        .merge(super_agent::routes())
        .merge(push::routes())
        .merge(mobile::routes())
        .merge(llm::routes())
        .merge(logs::routes())
        .merge(agents::routes())
        .merge(deck::routes())
        .merge(projects::routes())
        .merge(project_team::routes());
    let (router, spec) = OpenApiRouter::with_openapi(AdminApiDoc::openapi())
        .nest("/v1", v1)
        .split_for_parts();
    let router = router.merge(openapi::spec_route(spec.clone()));
    (router, spec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admin_v1_router_assembles_without_panic() {
        let _ = v1_router_and_spec();
    }
}
