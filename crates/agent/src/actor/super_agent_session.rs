//! Feed committed owner inputs and Work notices to their SuperAgentSession Actor in log order.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use baybo_channels::{Channel, wire::ActivityKind};
use baybo_model::event_log::EventRef;
use baybo_model::{ChannelType, ChatMessage, ContentBlock, LlmPin, Role, SessionId};
use baybo_session::{SessionMessageAppendOutcome, SuperAgentSessionAppend};
use baybo_storage::sqlite::SqliteEventLog;
use baybo_store::event_log::{Event, EventSubscription, LoggedEvent, MAX_EVENT_PAGE};
use baybo_store::session::SuperAgentSessionIntent;
use baybo_store::work::NotificationRequested;
use chrono::Utc;
use futures::future::BoxFuture;
use tokio::sync::{Notify, broadcast, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::actor::{AgentActor, AgentMessage};
use crate::runtime::worker::Worker;
use crate::{ActorSpawner, AgentSupervisor};

pub const SUPER_AGENT_SESSION_CONSUMER: &str = "super-agent-session";
pub const SUPER_AGENT_SESSION_SUBSCRIPTION_VERSION: u32 = 1;
const PAGE_SIZE: usize = 64;

/// Intake resolves the accepted input by its receipt event, under current owner permissions.
pub struct SuperAgentSessionInput {
    pub session_id: SessionId,
    pub owner: String,
    pub client_event_id: String,
    pub text: String,
}

pub struct SuperAgentSessionConfig {
    pub session_id: SessionId,
    pub worker: Arc<Worker>,
    pub supervisor: AgentSupervisor,
    pub spawn: ActorSpawner,
    pub channel: Arc<Channel>,
}

pub type SuperAgentSessionInputReader<E> =
    Arc<dyn Fn(EventRef, E) -> BoxFuture<'static, Result<SuperAgentSessionInput>> + Send + Sync>;

struct SuperAgentSessionTarget {
    session_id: SessionId,
    worker: Arc<Worker>,
    channel: Arc<Channel>,
    replies: broadcast::Sender<i64>,
}

pub struct SuperAgentSessionInbox<E> {
    target: Arc<SuperAgentSessionTarget>,
    supervisor: AgentSupervisor,
    spawn: ActorSpawner,
    subscription: Arc<dyn EventSubscription>,
    read_input: SuperAgentSessionInputReader<E>,
}

impl<E> SuperAgentSessionInbox<E> {
    /// Subscribe before starting the inbox. Only new assistant rows signal a push.
    pub fn subscribe_replies(&self) -> (&SessionId, broadcast::Receiver<i64>) {
        (&self.target.session_id, self.target.replies.subscribe())
    }
}

impl<E: Event + Send + 'static> SuperAgentSessionInbox<E> {
    /// E is the accepted input. A single acceptance can lead to multiple assignments.
    pub fn subscribe(
        events: &SqliteEventLog,
        config: SuperAgentSessionConfig,
        read_input: SuperAgentSessionInputReader<E>,
    ) -> Result<Self> {
        ensure!(
            config.channel.channel_type() == &ChannelType::owner()
                && config.channel.as_subscribed().is_some(),
            "SuperAgentSession requires the owner channel"
        );
        let scope = config.worker.delivery_scope();
        ensure!(
            !scope.0.trim().is_empty()
                && !config.session_id.as_str().trim().is_empty()
                && !config.worker.owner().trim().is_empty(),
            "missing SuperAgentSession identity"
        );
        let subscription = events.subscribe(
            scope.clone(),
            SUPER_AGENT_SESSION_CONSUMER.into(),
            SUPER_AGENT_SESSION_SUBSCRIPTION_VERSION,
        );
        Ok(Self {
            target: Arc::new(SuperAgentSessionTarget {
                session_id: config.session_id,
                worker: config.worker,
                channel: config.channel,
                replies: broadcast::Sender::new(PAGE_SIZE),
            }),
            supervisor: config.supervisor,
            spawn: config.spawn,
            subscription,
            read_input,
        })
    }

    /// Bound the work per poll, including intentional skips. Losing a
    /// checkpoint race invalidates the remainder of this snapshot.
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
            &row.scope == target.worker.delivery_scope(),
            "SuperAgentSession scope mismatch"
        );
        let reference = row.reference;
        let intent = if let Some(request) = row.decode::<NotificationRequested>()? {
            ensure!(
                request.super_agent_session_id == target.session_id,
                "SuperAgentSession destination mismatch"
            );
            Pending::Notice(request)
        } else if let Some(input) = row.decode::<E>()? {
            let read = self.read_input.clone();
            Pending::Input {
                intent: SuperAgentSessionIntent::Input {
                    producer: E::PRODUCER,
                    kind: E::KIND,
                    version: E::VERSION,
                },
                read: Box::pin(async move { read(reference, input).await }),
            }
        } else {
            return Ok(());
        };
        let session = target
            .worker
            .open_super_agent_session(&target.session_id)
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
    Input {
        intent: SuperAgentSessionIntent,
        read: BoxFuture<'static, Result<SuperAgentSessionInput>>,
    },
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
        let worker = &target.worker;
        let source = reference.id;
        ensure!(
            session.id == target.session_id && session.is_super_agent_session_for(worker.owner()),
            "SuperAgentSession Actor mismatch"
        );
        if let Some(ordinal) = resources
            .session_manager
            .find_message_ordinal_by_source_event_id(&session.id, &source.to_string())
            .await?
        {
            return Ok(Some(SessionMessageAppendOutcome::Existing { ordinal }));
        }
        let (intent, message) = match pending {
            Pending::Input { intent, read } => {
                let input = tokio::select! {
                    _ = resources.actor_token.cancelled() => anyhow::bail!("SuperAgentSession stopped"),
                    _ = reply.closed() => anyhow::bail!("SuperAgentSession consumer paused"),
                    result = read => result,
                }
                .map_err(|_| anyhow::anyhow!("SuperAgentSession input unavailable"))?;
                ensure!(
                    input.session_id == session.id
                        && input.owner == worker.owner()
                        && !input.client_event_id.trim().is_empty()
                        && input.client_event_id.trim() == input.client_event_id,
                    "SuperAgentSession input identity mismatch"
                );
                let text = worker.sanitize_session_input(&input.text).await?;
                let message = ChatMessage::user(vec![ContentBlock::Text(text)])
                    .with_platform_msg_id(input.client_event_id);
                (intent, message)
            }
            Pending::Notice(request) => {
                let Some(text) = worker.notification(source, &request, &session.id).await? else {
                    return Ok(None);
                };
                (
                    SuperAgentSessionIntent::Notification(request),
                    ChatMessage::assistant(vec![ContentBlock::Text(text)]),
                )
            }
        };
        let evidence = SuperAgentSessionAppend {
            scope: worker.delivery_scope().clone(),
            owner: worker.owner().to_owned(),
            source,
            intent,
        };
        let outcome = resources
            .agent_loop
            .append_super_agent_session(&session.id, &evidence, &message)
            .await?;
        if outcome.was_inserted() {
            let activity = if message.role == Role::Assistant {
                let _ = target.replies.send(outcome.ordinal());
                ActivityKind::Assistant
            } else {
                ActivityKind::User
            };
            if let Some(channel) = target.channel.as_subscribed() {
                channel.broadcast_session_activity(session.id.clone(), activity, Utc::now());
            }
        }
        Ok(Some(outcome))
    }
}
