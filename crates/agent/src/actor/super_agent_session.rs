//! Ordered delivery from an owner-scoped live subscription to the single SuperAgentSession Actor.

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
use baybo_turn::{SuperAgentDeliveryInput, TurnInput, TurnOutput, TurnSpec};
use chrono::Utc;
use futures::future::BoxFuture;
use tokio::sync::{Notify, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::actor::{AgentActor, AgentMessage, mailbox::MailboxReceiver};
use crate::runtime::{scope, worker::Worker};
use crate::{ActorSpawner, AgentSupervisor};

pub const SUPER_AGENT_SESSION_CONSUMER: &str = "super-agent-session";
pub const SUPER_AGENT_SESSION_SUBSCRIPTION_VERSION: u32 = 1;
const PAGE_SIZE: usize = 64;

/// Intake resolves this projection by the exact committed echo request.
pub struct SuperAgentSessionEcho {
    pub session_id: SessionId,
    pub owner: String,
    pub client_event_id: String,
    pub text: String,
}

pub struct SuperAgentSessionDeliveryConfig {
    pub session_id: SessionId,
    pub worker: Arc<Worker>,
    pub supervisor: AgentSupervisor,
    pub spawn: ActorSpawner,
    pub channel: Arc<Channel>,
}

pub type SuperAgentSessionEchoReader<E> =
    Arc<dyn Fn(EventRef, E) -> BoxFuture<'static, Result<SuperAgentSessionEcho>> + Send + Sync>;

struct SuperAgentSessionTarget {
    session_id: SessionId,
    worker: Arc<Worker>,
    channel: Arc<Channel>,
}

pub struct SuperAgentSessionDelivery<E> {
    target: Arc<SuperAgentSessionTarget>,
    supervisor: AgentSupervisor,
    spawn: ActorSpawner,
    subscription: Arc<dyn EventSubscription>,
    read_echo: SuperAgentSessionEchoReader<E>,
}

impl<E: Event + Send + 'static> SuperAgentSessionDelivery<E> {
    /// E must be intake's echo intent, never its acceptance or assignment fact.
    pub fn subscribe(
        events: &SqliteEventLog,
        config: SuperAgentSessionDeliveryConfig,
        read_echo: SuperAgentSessionEchoReader<E>,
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
            }),
            supervisor: config.supervisor,
            spawn: config.spawn,
            subscription,
            read_echo,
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
                self.process(row).await.with_context(|| {
                    format!("SuperAgentSession delivery at position {}", next.0)
                })?;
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
        } else if let Some(echo) = row.decode::<E>()? {
            let read = self.read_echo.clone();
            Pending::Echo {
                intent: SuperAgentSessionIntent::Echo {
                    producer: E::PRODUCER,
                    kind: E::KIND,
                    version: E::VERSION,
                },
                read: Box::pin(async move { read(reference, echo).await }),
            }
        } else {
            return Ok(());
        };
        let session = target
            .worker
            .open_super_agent_session(&target.session_id)
            .await?;
        let (reply, result) = oneshot::channel();
        let message = AgentMessage::SuperAgentSessionDelivery(Box::new(SuperAgentSessionRequest {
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
            .context("SuperAgentSession Actor closed before delivery")??;
        debug!(source = %reference.id, ?outcome, "SuperAgentSession delivery confirmed");
        Ok(())
    }

    /// Run as an independent Gateway task. A paused or failed pass leaves
    /// everything after its last successful acknowledgement recoverable.
    pub async fn run(&self, wake: &Notify, poll: Duration, shutdown: CancellationToken) {
        if poll.is_zero() {
            warn!("SuperAgentSession delivery requires a positive scan interval");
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
                        warn!(%reason, "SuperAgentSession delivery blocked by a malformed or unsupported event");
                    } else {
                        warn!(%error, "SuperAgentSession delivery paused until next scan");
                    }
                    false
                }
            };
        }
    }
}

enum Pending {
    Notice(NotificationRequested),
    Echo {
        intent: SuperAgentSessionIntent,
        read: BoxFuture<'static, Result<SuperAgentSessionEcho>>,
    },
}

type Confirmation = Result<Option<SessionMessageAppendOutcome>>;

/// Only the scoped consumer can construct an envelope. The mailbox owns
/// the one-shot reply until the durable outcome is known.
pub struct SuperAgentSessionRequest {
    reference: EventRef,
    target: Arc<SuperAgentSessionTarget>,
    intent: Pending,
    reply: oneshot::Sender<Confirmation>,
}

impl std::fmt::Debug for SuperAgentSessionRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SuperAgentSessionRequest")
            .field("reference", &self.reference)
            .finish_non_exhaustive()
    }
}

impl AgentActor {
    pub(super) async fn run_super_agent_session(
        &mut self,
        mut mailbox: MailboxReceiver<AgentMessage>,
    ) {
        loop {
            let message = tokio::select! {
                biased;
                _ = self.volatile.actor_token.cancelled() => break,
                message = mailbox.recv() => message,
            };
            match message {
                None | Some(AgentMessage::ActorStop) => break,
                Some(AgentMessage::SuperAgentSessionDelivery(request)) => {
                    let SuperAgentSessionRequest {
                        target,
                        reference,
                        intent,
                        mut reply,
                    } = *request;
                    if reply.is_closed() {
                        continue;
                    }
                    let result = self
                        .deliver_to_super_agent_session(&target, reference, intent, &mut reply)
                        .await;
                    let _ = reply.send(result);
                }
                Some(_) => {
                    warn!(session_id = %self.durable.session.id, "rejected non-delivery on SuperAgentSession")
                }
            }
        }
        self.volatile.actor_token.cancel();
    }

    async fn deliver_to_super_agent_session(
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
            Pending::Echo { intent, read } => {
                let echo = tokio::select! {
                    _ = resources.actor_token.cancelled() => anyhow::bail!("SuperAgentSession stopped"),
                    _ = reply.closed() => anyhow::bail!("SuperAgentSession consumer paused"),
                    result = read => result,
                }
                .map_err(|_| anyhow::anyhow!("SuperAgentSession echo unavailable"))?;
                ensure!(
                    echo.session_id == session.id
                        && echo.owner == worker.owner()
                        && !echo.client_event_id.trim().is_empty()
                        && echo.client_event_id.trim() == echo.client_event_id,
                    "SuperAgentSession echo identity mismatch"
                );
                let text = worker.sanitize_echo(&echo.text).await?;
                let message = ChatMessage::user(vec![ContentBlock::Text(text)])
                    .with_platform_msg_id(echo.client_event_id);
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
        let spec = TurnSpec {
            session_id: session.id.clone(),
            origin: session.trigger.kind(),
            parent_turn_id: None,
            input: TurnInput::SuperAgentDelivery(SuperAgentDeliveryInput {
                source_event_id: source,
            }),
        };
        let agent = &mut resources.agent_loop;
        let outcome = scope::with_turn(
            &resources.turn_lifecycle,
            resources.actor_token.child_token(),
            spec,
            |_| async {
                if let SuperAgentSessionIntent::Notification(request) = &evidence.intent
                    && worker
                        .check_notification(source, request, &session.id)
                        .await?
                        .is_none()
                {
                    return Ok((
                        TurnOutput::Structured {
                            value: serde_json::json!({"suppressed": true}),
                        },
                        None,
                    ));
                }
                let outcome = agent
                    .append_super_agent_session(&session.id, &evidence, &message)
                    .await?;
                let assistant = message.role == Role::Assistant;
                if outcome.was_inserted()
                    && let Some(channel) = target.channel.as_subscribed()
                {
                    let activity = if assistant {
                        ActivityKind::Assistant
                    } else {
                        ActivityKind::User
                    };
                    channel.broadcast_session_activity(session.id.clone(), activity, Utc::now());
                }
                let output = if outcome.was_inserted() && assistant {
                    TurnOutput::Message {
                        content: Vec::new(),
                        ordinal: Some(outcome.ordinal()),
                    }
                } else {
                    TurnOutput::Structured {
                        value: serde_json::json!({ "ordinal": outcome.ordinal() }),
                    }
                };
                Ok((output, Some(outcome)))
            },
        )
        .await?;
        Ok(outcome)
    }
}
