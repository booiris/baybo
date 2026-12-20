//! Durable work events shared by assignment, execution and delivery.

use baybo_model::event_log::EventSubject;
use baybo_model::{AttemptId, EventId, SessionId, TurnId, WorkId};

use crate::event_log::domain_events;

pub fn work_subject(work_id: &WorkId) -> EventSubject {
    EventSubject::new("work", work_id)
}

domain_events! {
    "work", work_subject(work_id) {
        WorkInputAssigned(version = 1) {
            work_id: WorkId,
            input_seq: u64,
            source_event_id: EventId,
        }
        AttemptClaimed(version = 1) {
            work_id: WorkId,
            attempt_id: AttemptId,
            session_id: SessionId,
            turn_id: TurnId,
            through_seq: u64,
        }
        AttemptEnded(version = 1) {
            work_id: WorkId,
            attempt_id: AttemptId,
            turn_id: TurnId,
        }
        WorkCompleted(version = 1) {
            work_id: WorkId,
            result_version: u64,
        }
        NotificationRequested(version = 1) {
            work_id: WorkId,
            result_version: u64,
            home_session_id: SessionId,
        }
    }
}
