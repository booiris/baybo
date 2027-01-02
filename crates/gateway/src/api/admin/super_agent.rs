//! Authenticated owner operations, enabled only with an assembled runtime.
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::Request;
use axum::extract::{
    DefaultBodyLimit, FromRequestParts, Path, Query, State, rejection::JsonRejection,
};
use axum::http::{StatusCode, request::Parts};
use baybo_model::WorkId;
use baybo_super_agent::intake::{Intake, MAX_TEXT_BYTES, WorkStatus};
use baybo_super_agent::{GrantError, SuperAgentError, WorkSnapshot};
use futures::future::BoxFuture;
use utoipa_axum::{router::OpenApiRouter, routes};

use crate::api::dto::{ErrorBody, ListResponse};
use crate::auth::{AuthedClient, OWNER_USER_ID};
use crate::server::AdminState;

mod dto;
use dto::*;

const DEFAULT_PAGE: u32 = 30;
const MAX_REQUEST_BYTES: usize = MAX_TEXT_BYTES * 2;
const STOP_TIMEOUT: Duration = Duration::from_secs(2);

pub type StopWork = Arc<
    dyn Fn(&'static str, WorkId, Duration) -> BoxFuture<'static, anyhow::Result<WorkSnapshot>>
        + Send
        + Sync,
>;

#[derive(Clone)]
pub struct SuperAgentApi {
    pub intake: Intake,
    pub wake: Arc<dyn Fn() + Send + Sync>,
    pub stop: StopWork,
    pub dispatch: Arc<dyn Fn(Option<DispatchPause>) -> WorkDispatchStatus + Send + Sync>,
}

#[derive(serde::Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DispatchPause {
    pub paused: bool,
}

#[derive(serde::Serialize, utoipa::ToSchema)]
pub struct WorkDispatchStatus {
    /// Operator pause for this Gateway process.
    pub paused: bool,
    /// Effective availability also requires live policy and a running Gateway.
    pub enabled: bool,
    /// Work IDs awaiting exit confirmation at the last complete scan.
    pub pending_exits: Vec<String>,
}

type Rejection = (StatusCode, Json<ErrorBody>);
type ApiResult<T> = Result<T, Rejection>;

fn reject(status: StatusCode, message: &str) -> Rejection {
    (
        status,
        Json(ErrorBody {
            error: message.into(),
        }),
    )
}

fn bad_request() -> Rejection {
    reject(StatusCode::BAD_REQUEST, "invalid super agent request")
}

fn unavailable() -> Rejection {
    reject(StatusCode::SERVICE_UNAVAILABLE, "super agent unavailable")
}

fn error(err: SuperAgentError) -> Rejection {
    match err {
        SuperAgentError::NotFound => reject(StatusCode::NOT_FOUND, "work or receipt not found"),
        SuperAgentError::InvalidRequest => bad_request(),
        SuperAgentError::Denied | SuperAgentError::Grant(GrantError::Denied(_)) => {
            reject(StatusCode::FORBIDDEN, "work access denied")
        }
        SuperAgentError::InputConflict => reject(
            StatusCode::CONFLICT,
            "client_event_id already used for a different request",
        ),
        SuperAgentError::BudgetExhausted => reject(StatusCode::CONFLICT, &err.to_string()),
        SuperAgentError::InvalidInput => {
            reject(StatusCode::CONFLICT, "work state or question changed")
        }
        SuperAgentError::Full => reject(
            StatusCode::TOO_MANY_REQUESTS,
            "owner intake capacity exhausted",
        ),
        _ => unavailable(),
    }
}

impl FromRequestParts<AdminState> for SuperAgentApi {
    type Rejection = Rejection;

    async fn from_request_parts(parts: &mut Parts, state: &AdminState) -> ApiResult<Self> {
        if !matches!(
            parts.extensions.get::<AuthedClient>(),
            Some(AuthedClient::Web | AuthedClient::Device { .. })
        ) {
            return Err(reject(
                StatusCode::UNAUTHORIZED,
                "owner authentication required",
            ));
        }
        let api = state.super_agent.as_ref().ok_or_else(unavailable)?;
        if api.intake.owner() != OWNER_USER_ID
            || api.intake.workspace() != state.workspace_paths.root()
        {
            return Err(unavailable());
        }
        Ok(api.clone())
    }
}

pub(super) fn routes() -> OpenApiRouter<AdminState> {
    OpenApiRouter::new()
        .routes(routes!(get_super_agent_session))
        .routes(routes!(get_dispatch, set_dispatch))
        .routes(routes!(accept_input))
        .routes(routes!(get_input))
        .routes(routes!(list_work))
        .routes(routes!(get_work))
        .routes(routes!(cancel_work))
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
}

#[utoipa::path(
    get, path="/super-agent/dispatch", tag="super-agent",
    responses(
        (status=200, description="Owner dispatch and exit checks", body=WorkDispatchStatus),
        (status=401, description="Unauthorized"),
        (status=503, description="Runtime unavailable", body=ErrorBody),
    )
)]
async fn get_dispatch(api: SuperAgentApi) -> Json<WorkDispatchStatus> {
    Json((api.dispatch)(None))
}

#[utoipa::path(
    put, path="/super-agent/dispatch", tag="super-agent",
    request_body = DispatchPause,
    responses(
        (status=200, description="Pause or resume new claims and redelivery until Gateway restart", body=WorkDispatchStatus),
        (status=400, description="Invalid pause request", body=ErrorBody),
        (status=401, description="Unauthorized"),
        (status=503, description="Runtime unavailable", body=ErrorBody),
    )
)]
async fn set_dispatch(
    api: SuperAgentApi,
    body: Result<Json<DispatchPause>, JsonRejection>,
) -> ApiResult<Json<WorkDispatchStatus>> {
    let Json(change) = body.map_err(|_| bad_request())?;
    Ok(Json((api.dispatch)(Some(change))))
}

#[utoipa::path(
    get, path="/super-agent/session", tag="super-agent",
    responses(
        (status=200, description="Stable read-only conversation for the authenticated owner", body=SuperAgentSessionAddress),
        (status=401, description="Unauthorized"),
        (status=503, description="Session binding unavailable", body=ErrorBody),
    )
)]
async fn get_super_agent_session(api: SuperAgentApi) -> Json<SuperAgentSessionAddress> {
    Json(SuperAgentSessionAddress {
        super_agent_session_id: api.intake.super_agent_session_id().to_string(),
    })
}

#[utoipa::path(
    post, path="/super-agent/inputs", tag="super-agent",
    request_body = SuperAgentInput,
    responses(
        (status=202, description="Input durably accepted. Execution may still be queued.", body=InputReceipt),
        (status=400, description="Invalid input or target", body=ErrorBody),
        (status=401, description="Unauthorized"),
        (status=403, description="Denied by live or accepted policy", body=ErrorBody),
        (status=404, description="Unknown target", body=ErrorBody),
        (status=409, description="Key conflict, outdated target state or insufficient execution budget", body=ErrorBody),
        (status=413, description="Request or text too large", body=ErrorBody),
        (status=429, description="Intake capacity exhausted", body=ErrorBody),
        (status=503, description="Intake unavailable", body=ErrorBody),
    )
)]
async fn accept_input(
    api: SuperAgentApi,
    State(state): State<AdminState>,
    body: Result<Json<SuperAgentInput>, JsonRejection>,
) -> ApiResult<(StatusCode, Json<InputReceipt>)> {
    let large = || reject(StatusCode::PAYLOAD_TOO_LARGE, "input too large");
    let Json(input) = body.map_err(|err| {
        if err.status() == StatusCode::PAYLOAD_TOO_LARGE {
            large()
        } else {
            bad_request()
        }
    })?;
    let (key, intent, content) = input.into_parts()?;
    if content.len() > MAX_TEXT_BYTES {
        return Err(large());
    }
    let text = state
        .security_gateway
        .sanitize_answer_text(&content)
        .await
        .map_err(|err| match err {
            baybo_security::SecurityError::Violation(_) => bad_request(),
            _ => unavailable(),
        })?;
    if text.len() > MAX_TEXT_BYTES {
        return Err(large());
    }
    let receipt = api
        .intake
        .accept(key, intent, text, || (api.wake)())
        .await
        .map_err(error)?;
    Ok((
        StatusCode::ACCEPTED,
        Json(InputReceipt::new(receipt, &api.intake)),
    ))
}

#[utoipa::path(
    get, path="/super-agent/inputs/{receipt_id}", tag="super-agent",
    params(("receipt_id"=String, Path, description="Acceptance event ID")),
    responses(
        (status=200, description="Pending or assigned receipt and all associated Work in assignment order", body=InputProgress),
        (status=400, description="Invalid receipt ID", body=ErrorBody),
        (status=401, description="Unauthorized"),
        (status=404, description="Unknown receipt", body=ErrorBody),
        (status=503, description="Intake unavailable", body=ErrorBody),
    )
)]
async fn get_input(api: SuperAgentApi, Path(id): Path<String>) -> ApiResult<Json<InputProgress>> {
    let (receipt, work) = api
        .intake
        .receipt(id.parse().map_err(|_| bad_request())?)
        .await
        .map_err(error)?;
    Ok(Json(InputProgress::new(receipt, work, &api.intake)))
}

#[utoipa::path(
    get, path="/super-agent/work", tag="super-agent",
    params(WorkQuery),
    responses(
        (status=200, description="All states in Work ID order", body=inline(ListResponse<SuperAgentWork>)),
        (status=400, description="Invalid cursor or page size", body=ErrorBody),
        (status=401, description="Unauthorized"),
        (status=503, description="Intake unavailable", body=ErrorBody),
    )
)]
async fn list_work(
    api: SuperAgentApi,
    query: Result<Query<WorkQuery>, axum::extract::rejection::QueryRejection>,
) -> ApiResult<Json<ListResponse<SuperAgentWork>>> {
    let Query(query) = query.map_err(|_| bad_request())?;
    let after = query
        .cursor
        .map(|s| s.parse())
        .transpose()
        .map_err(|_| bad_request())?;
    let page = api
        .intake
        .page(after, query.limit.unwrap_or(DEFAULT_PAGE))
        .await
        .map_err(error)?;
    Ok(Json(ListResponse::with_next_cursor(
        page.items.into_iter().map(Into::into).collect(),
        page.next_cursor.map(|id| id.to_string()),
    )))
}

#[utoipa::path(
    get, path="/super-agent/work/{id}", tag="super-agent",
    params(("id"=String, Path, description="Work ID")),
    responses(
        (status=200, description="Current progress and permitted references", body=SuperAgentWork),
        (status=400, description="Invalid ID", body=ErrorBody),
        (status=401, description="Unauthorized"),
        (status=404, description="Unknown work", body=ErrorBody),
        (status=503, description="Intake unavailable", body=ErrorBody),
    )
)]
async fn get_work(api: SuperAgentApi, Path(id): Path<String>) -> ApiResult<Json<SuperAgentWork>> {
    let work = api
        .intake
        .work(id.parse().map_err(|_| bad_request())?)
        .await
        .map_err(error)?;
    Ok(Json(work.into()))
}

#[utoipa::path(
    post, path="/super-agent/work/{id}/cancel", tag="super-agent",
    params(("id"=String, Path, description="Work ID")),
    responses(
        (status=200, description="Durable stopping, cancelled or terminal state", body=SuperAgentWork),
        (status=400, description="Invalid ID or unexpected body", body=ErrorBody),
        (status=401, description="Unauthorized"),
        (status=404, description="Unknown work", body=ErrorBody),
        (status=503, description="Stop not yet confirmed. Retry by ID.", body=ErrorBody),
    )
)]
async fn cancel_work(
    api: SuperAgentApi,
    Path(id): Path<String>,
    request: Request,
) -> ApiResult<Json<SuperAgentWork>> {
    if axum::body::to_bytes(request.into_body(), 0).await.is_err() {
        return Err(bad_request());
    }
    let id = id.parse().map_err(|_| bad_request())?;
    let before = api.intake.work(id).await.map_err(error)?;
    if before.status.is_terminal() {
        return Ok(Json(before.into()));
    }
    // A lost stop response can still leave a committed stop. Only report the durable state.
    let _ = tokio::time::timeout(STOP_TIMEOUT, (api.stop)(OWNER_USER_ID, id, STOP_TIMEOUT)).await;
    let work = api.intake.work(id).await.map_err(error)?;
    if work.status.is_terminal() || work.status == WorkStatus::Stopping {
        Ok(Json(work.into()))
    } else {
        Err(unavailable())
    }
}
