//! Feed committed owner inputs and Work notices to their SuperAgentSession Actor in log order.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use baybo_channels::{Channel, wire::ActivityKind};
use baybo_model::event_log::EventRef;
use baybo_model::{ChannelType, ChatMessage, ContentBlock, LlmPin, SessionId, WorkId};
use baybo_session::{SessionManager, SessionMessageAppendOutcome, SuperAgentSessionAppend};
use baybo_storage::sqlite::SqliteEventLog;
use baybo_store::event_log::{EventSubscription, LoggedEvent, MAX_EVENT_PAGE};
use baybo_store::session::SuperAgentSessionIntent;
use baybo_store::work::NotificationRequested;
use baybo_store::work::intake::SuperAgentInputAccepted;
use baybo_super_agent::intake::Intake;
use baybo_super_agent::super_agent_session::{Delivery, SessionNotification};
use baybo_super_agent::{CurrentGrant, SuperAgentError, SuperAgentManager};
use chrono::Utc;
use futures::future::BoxFuture;
use tokio::sync::{Notify, broadcast, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::actor::{AgentActor, AgentMessage};
use crate::{ActorSpawner, AgentLoop, AgentSupervisor};

pub const SUPER_AGENT_SESSION_CONSUMER: &str = "super-agent-session";
pub const SUPER_AGENT_SESSION_SUBSCRIPTION_VERSION: u32 = 1;
const PAGE_SIZE: usize = 64;

/// Intake resolves the accepted input by its receipt event, under current owner permissions.
pub struct SuperAgentSessionInput {
    pub receipt: SuperAgentInputAccepted,
    pub text: String,
}

pub struct SuperAgentSessionConfig {
    pub super_agent_session_id: SessionId,
    pub owner: String,
    pub sessions: Arc<SessionManager>,
    pub manager: SuperAgentManager,
    pub current_grant: CurrentGrant,
    pub read_result: SuperAgentSessionResultReader,
    pub supervisor: AgentSupervisor,
    pub spawn: ActorSpawner,
    pub channel: Arc<Channel>,
}

pub type SuperAgentSessionInputReader = Arc<
    dyn Fn(EventRef, SuperAgentInputAccepted) -> BoxFuture<'static, Result<SuperAgentSessionInput>>
        + Send
        + Sync,
>;

/// Resolve the exact committed acceptance independently of Worker permissions.
pub fn accepted_input_reader(intake: Intake) -> SuperAgentSessionInputReader {
    Arc::new(move |reference, receipt| {
        let intake = intake.clone();
        Box::pin(async move {
            let input = intake.read_accepted_input(reference, &receipt).await?;
            Ok(SuperAgentSessionInput {
                receipt,
                text: input.text,
            })
        })
    })
}

/// Bind to the running scheduler's owner-checked result operation.
pub type SuperAgentSessionResultReader =
    Arc<dyn Fn(&str, WorkId) -> BoxFuture<'_, Result<String, SuperAgentError>> + Send + Sync>;

struct SuperAgentSessionTarget {
    session_id: SessionId,
    owner: String,
    manager: SuperAgentManager,
    current_grant: CurrentGrant,
    read_result: SuperAgentSessionResultReader,
    channel: Arc<Channel>,
    replies: broadcast::Sender<i64>,
    read_input: SuperAgentSessionInputReader,
}

pub struct SuperAgentSessionInbox {
    target: Arc<SuperAgentSessionTarget>,
    sessions: Arc<SessionManager>,
    supervisor: AgentSupervisor,
    spawn: ActorSpawner,
    subscription: Arc<dyn EventSubscription>,
}

impl SuperAgentSessionInbox {
    /// Subscribe before starting the inbox. Only new assistant rows signal a push.
    pub fn subscribe_replies(&self) -> (&SessionId, broadcast::Receiver<i64>) {
        (&self.target.session_id, self.target.replies.subscribe())
    }

    /// A single acceptance can lead to multiple assignments.
    pub fn subscribe(
        events: &SqliteEventLog,
        config: SuperAgentSessionConfig,
        read_input: SuperAgentSessionInputReader,
    ) -> Result<Self> {
        ensure!(
            config.channel.channel_type() == &ChannelType::owner()
                && config.channel.as_subscribed().is_some(),
            "SuperAgentSession requires the owner channel"
        );
        let scope = config.manager.delivery_scope();
        ensure!(
            !scope.0.trim().is_empty()
                && !config.super_agent_session_id.as_str().trim().is_empty()
                && !config.owner.trim().is_empty(),
            "missing SuperAgentSession identity"
        );
        let subscription = events.subscribe(
            scope.clone(),
            SUPER_AGENT_SESSION_CONSUMER.into(),
            SUPER_AGENT_SESSION_SUBSCRIPTION_VERSION,
        );
        Ok(Self {
            target: Arc::new(SuperAgentSessionTarget {
                session_id: config.super_agent_session_id,
                owner: config.owner,
                manager: config.manager,
                current_grant: config.current_grant,
                read_result: config.read_result,
                channel: config.channel,
                replies: broadcast::Sender::new(PAGE_SIZE),
                read_input,
            }),
            sessions: config.sessions,
            supervisor: config.supervisor,
            spawn: config.spawn,
            subscription,
        })
    }

    /// Bound the work per poll, including intentional skips. Losing a
    /// checkpoint race invalidates the remainder of this snapshot. This
    /// cursor acknowledges transcript writes only, never routing decisions.
    pub async fn process_page(&self, limit: usize) -> Result<usize> {
        ensure!(
            (1..=MAX_EVENT_PAGE).contains(&limit),
            "invalid SuperAgentSession page size"
        );
        let mut processed = 0;
        while processed < limit {
            let page = self.subscription.pending(limit - processed).await?;
            if page.events.is_empty() {
                break;
            }
            let mut expected = page.checkpoint;
            for row in page.events {
                let next = row.reference.position;
                self.process(row)
                    .await
                    .with_context(|| format!("SuperAgentSession event at position {}", next.0))?;
                if !self.subscription.acknowledge(expected, next).await? {
                    break;
                }
                expected = next;
                processed += 1;
            }
        }
        Ok(processed)
    }

    async fn process(&self, row: LoggedEvent) -> Result<()> {
        let target = &self.target;
        ensure!(
            &row.scope == target.manager.delivery_scope(),
            "SuperAgentSession scope mismatch"
        );
        let reference = row.reference;
        let intent = if let Some(request) = row.decode::<NotificationRequested>()? {
            ensure!(
                request.super_agent_session_id == target.session_id,
                "SuperAgentSession destination mismatch"
            );
            Pending::Notice(request)
        } else if let Some(input) = row.decode::<SuperAgentInputAccepted>()? {
            ensure!(
                input.matches_target(reference.id, &target.session_id, &target.owner),
                "SuperAgentSession receipt mismatch"
            );
            Pending::Input(input)
        } else {
            return Ok(());
        };
        let session = self
            .sessions
            .get_or_create_super_agent_session(&target.session_id, &target.owner)
            .await?;
        let (reply, result) = oneshot::channel();
        let message = AgentMessage::SuperAgentSession(Box::new(SuperAgentSessionEvent {
            reference,
            target: target.clone(),
            intent,
            reply,
        }));
        ensure!(
            self.supervisor
                .route_session(
                    &session,
                    message,
                    &self.spawn,
                    std::future::ready(LlmPin::default())
                )
                .await,
            "SuperAgentSession mailbox unavailable"
        );
        let outcome = result
            .await
            .context("SuperAgentSession Actor closed before confirming the write")??;
        debug!(source = %reference.id, ?outcome, "SuperAgentSession event confirmed");
        Ok(())
    }

    /// Run as an independent Gateway task. A paused or failed pass leaves
    /// everything after its last successful acknowledgement recoverable.
    pub async fn run(&self, wake: &Notify, poll: Duration, shutdown: CancellationToken) {
        if poll.is_zero() {
            warn!("SuperAgentSession inbox requires a positive scan interval");
            return;
        }
        let mut ready = true;
        loop {
            if !ready {
                tokio::select! {
                    _ = shutdown.cancelled() => return,
                    _ = wake.notified() => {},
                    _ = tokio::time::sleep(poll) => {},
                }
            }
            let result = tokio::select! {
                biased;
                _ = shutdown.cancelled() => return,
                result = self.process_page(PAGE_SIZE) => result,
            };
            ready = match result {
                Ok(count) => count == PAGE_SIZE,
                Err(error) => {
                    if let Some(reason) =
                        error.downcast_ref::<baybo_store::error::EventDecodeError>()
                    {
                        warn!(%reason, "SuperAgentSession inbox blocked by a malformed or unsupported event");
                    } else {
                        warn!(%error, "SuperAgentSession inbox paused until next scan");
                    }
                    false
                }
            };
        }
    }
}

enum Pending {
    Notice(NotificationRequested),
    Input(SuperAgentInputAccepted),
}

impl SuperAgentSessionTarget {
    async fn prepare_message(
        &self,
        reference: EventRef,
        pending: Pending,
        agent: &AgentLoop,
        turns: &baybo_turn::TurnLifecycle,
    ) -> Result<Option<(SuperAgentSessionIntent, ChatMessage)>> {
        let request = match pending {
            Pending::Input(accepted) => {
                let input = (self.read_input)(reference, accepted.clone())
                    .await
                    .map_err(|_| anyhow::anyhow!("SuperAgentSession input unavailable"))?;
                ensure!(
                    input.receipt == accepted,
                    "SuperAgentSession input identity mismatch"
                );
                let text = agent.sanitize_session_text(&input.text).await?;
                let message = ChatMessage::super_agent_input(vec![ContentBlock::Text(text)])
                    .with_platform_msg_id(accepted.client_event_id);
                return Ok(Some((SuperAgentSessionIntent::Input, message)));
            }
            Pending::Notice(request) => request,
        };
        let notice = SessionNotification {
            source: reference.id,
            request: &request,
            destination: &self.session_id,
            owner: &self.owner,
        };
        let Delivery::Deliver(text) = notice
            .resolve(
                &self.manager,
                &self.current_grant,
                turns,
                |owner, work| (self.read_result)(owner, work),
                |body| async move { agent.sanitize_session_text(&body).await },
            )
            .await?
        else {
            return Ok(None);
        };
        Ok(Some((
            SuperAgentSessionIntent::Notification(request),
            ChatMessage::work_notification(vec![ContentBlock::Text(text)]),
        )))
    }
}

type Confirmation = Result<Option<SessionMessageAppendOutcome>>;

/// Only the scoped consumer can construct an envelope. The mailbox owns
/// the one-shot reply until the durable outcome is known.
pub struct SuperAgentSessionEvent {
    reference: EventRef,
    target: Arc<SuperAgentSessionTarget>,
    intent: Pending,
    reply: oneshot::Sender<Confirmation>,
}

impl std::fmt::Debug for SuperAgentSessionEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SuperAgentSessionEvent")
            .field("reference", &self.reference)
            .finish_non_exhaustive()
    }
}

impl AgentActor {
    pub(super) async fn handle_super_agent_session_event(
        &mut self,
        request: SuperAgentSessionEvent,
    ) {
        let SuperAgentSessionEvent {
            target,
            reference,
            intent,
            mut reply,
        } = request;
        if reply.is_closed() {
            return;
        }
        let result = self
            .append_session_event(&target, reference, intent, &mut reply)
            .await;
        let _ = reply.send(result);
    }

    async fn append_session_event(
        &mut self,
        target: &SuperAgentSessionTarget,
        reference: EventRef,
        pending: Pending,
        reply: &mut oneshot::Sender<Confirmation>,
    ) -> Confirmation {
        let session = &self.durable.session;
        let resources = &mut self.volatile;
        let source = reference.id;
        ensure!(
            session.id == target.session_id && session.is_super_agent_session_for(&target.owner),
            "SuperAgentSession Actor mismatch"
        );
        if let Some(ordinal) = resources
            .session_manager
            .find_message_ordinal_by_source_event_id(&session.id, &source.to_string())
            .await?
        {
            return Ok(Some(SessionMessageAppendOutcome::Existing { ordinal }));
        }
        let prepared = tokio::select! {
            _ = resources.actor_token.cancelled() => anyhow::bail!("SuperAgentSession stopped"),
            _ = reply.closed() => anyhow::bail!("SuperAgentSession consumer paused"),
            result = target.prepare_message(reference, pending, &resources.agent_loop, &resources.turn_lifecycle) => result?,
        };
        let Some((intent, message)) = prepared else {
            return Ok(None);
        };
        let evidence = SuperAgentSessionAppend {
            scope: target.manager.delivery_scope().clone(),
            owner: target.owner.clone(),
            source,
            intent,
        };
        let outcome = resources
            .agent_loop
            .append_super_agent_session(&session.id, &evidence, &message)
            .await?;
        if outcome.was_inserted() {
            let activity = match evidence.intent {
                SuperAgentSessionIntent::Notification(_) => {
                    let _ = target.replies.send(outcome.ordinal());
                    ActivityKind::Assistant
                }
                SuperAgentSessionIntent::Input => ActivityKind::User,
            };
            if let Some(channel) = target.channel.as_subscribed() {
                channel.broadcast_session_activity(session.id.clone(), activity, Utc::now());
            }
        }
        Ok(Some(outcome))
    }
}
