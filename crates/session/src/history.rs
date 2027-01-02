//! Display reads stay bound to the session admitted by SessionManager.

use baybo_model::{ChatMessage, MessageSource, Session};
use chrono::{DateTime, Utc};

use crate::{DeliveryOrigin, Result, SessionError, SessionStore, SuperAgentSessionMessageLink};

pub struct ChatHistory<'a> {
    session: Session,
    store: &'a dyn SessionStore,
}

pub struct HistoryMessage {
    pub ordinal: i64,
    pub created_at: DateTime<Utc>,
    pub message: ChatMessage,
    pub delivery: Option<SuperAgentSessionMessageLink>,
}

impl<'a> ChatHistory<'a> {
    pub(crate) fn new(session: Session, store: &'a dyn SessionStore) -> Self {
        Self { session, store }
    }

    pub fn session(&self) -> &Session {
        &self.session
    }

    /// Original rows, including superseded history but excluding compaction copies.
    pub async fn tail(&self, before: Option<i64>, limit: usize) -> Result<Vec<HistoryMessage>> {
        let rows = self
            .store
            .load_active_session_messages_tail(&self.session.id, before, limit)
            .await?;
        self.project(rows).await
    }

    pub async fn since(&self, after: i64, limit: usize) -> Result<Vec<HistoryMessage>> {
        let rows = self
            .store
            .load_active_session_messages_since(&self.session.id, after, limit)
            .await?;
        self.project(rows).await
    }

    pub async fn compaction_boundaries(&self) -> Result<Vec<(i64, DateTime<Utc>)>> {
        Ok(self.store.compaction_boundaries(&self.session.id).await?)
    }

    pub async fn message_ordinal(&self, client_key: &str) -> Result<Option<i64>> {
        Ok(self
            .store
            .find_message_ordinal_by_platform_msg_id(&self.session.id, client_key)
            .await?)
    }

    async fn project(
        &self,
        rows: Vec<(i64, DateTime<Utc>, ChatMessage)>,
    ) -> Result<Vec<HistoryMessage>> {
        let inbox = self.session.trigger.is_super_agent_session();
        let links = match (inbox, rows.first(), rows.last()) {
            (true, Some((first, ..)), Some((last, ..))) => {
                self.store
                    .super_agent_session_message_links(&self.session.id, *first, *last)
                    .await?
            }
            _ => Vec::new(),
        };
        let mut links = links.into_iter().peekable();
        let mut messages = Vec::with_capacity(rows.len());
        for (ordinal, created_at, message) in rows {
            let delivery = links.next_if(|link| link.ordinal == ordinal);
            let valid = match delivery.as_ref().map(|link| link.origin) {
                Some(DeliveryOrigin::SuperAgentInput) => {
                    message.source() == MessageSource::SuperAgentInput
                }
                Some(DeliveryOrigin::SuperAgentReply { .. }) => {
                    message.source() == MessageSource::SuperAgentReply
                }
                Some(DeliveryOrigin::WorkNotification { .. }) => {
                    message.source() == MessageSource::WorkNotification
                }
                None => !message.requires_source_event() && !(inbox && message.from_user()),
            };
            if !valid {
                return Err(SessionError::InvalidState(format!(
                    "invalid delivery reference at ordinal {ordinal}"
                )));
            }
            messages.push(HistoryMessage {
                ordinal,
                created_at,
                message,
                delivery,
            });
        }
        if links.next().is_some() {
            return Err(SessionError::InvalidState(
                "unmatched delivery reference".into(),
            ));
        }
        Ok(messages)
    }
}
