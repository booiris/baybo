//! Identity carried by a committed owner input. The material stays with Intake.

use baybo_model::event_log::EventSubject;
use baybo_model::{EventId, SessionId};

use crate::event_log::domain_events;

fn receipt_subject(id: &EventId) -> EventSubject {
    EventSubject::new("receipt", id)
}

domain_events! {
    "intake", receipt_subject(receipt_id) {
        SuperAgentInputAccepted(version = 1) {
            receipt_id: EventId,
            super_agent_session_id: SessionId,
            owner: String,
            client_event_id: String,
        }
    }
}

impl SuperAgentInputAccepted {
    pub fn matches_target(&self, source: EventId, session: &SessionId, owner: &str) -> bool {
        self.receipt_id == source
            && self.super_agent_session_id == *session
            && self.owner == owner
            && !self.client_event_id.is_empty()
            && self.client_event_id.trim() == self.client_event_id
    }
}
