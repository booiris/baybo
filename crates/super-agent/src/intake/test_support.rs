//! Fixture for tests that need a committed owner row without running an Actor.

use super::*;
use baybo_model::{ChatMessage, ContentBlock};
use baybo_session::{SessionManager, SuperAgentSessionAppend};
use baybo_store::session::SuperAgentSessionIntent;

pub async fn echo(intake: &Intake, sessions: &SessionManager, receipt: EventId) -> EchoedInput {
    let (source, input) = intake.accepted_event(receipt).await.unwrap().unwrap();
    let accepted = intake.read_accepted_input(source, &input).await.unwrap();
    let id = &accepted.super_agent_session_id;
    sessions
        .get_or_create_super_agent_session(id, &accepted.owner)
        .await
        .unwrap();
    let message = ChatMessage::super_agent_input(vec![ContentBlock::Text(accepted.text)])
        .with_platform_msg_id(accepted.client_event_id);
    let evidence = SuperAgentSessionAppend {
        scope: intake.scope().clone(),
        owner: accepted.owner,
        source: receipt,
        intent: SuperAgentSessionIntent::Input,
    };
    let outcome = sessions
        .append_super_agent_session_message(id, &evidence, &message)
        .await
        .unwrap();
    EchoedInput {
        source,
        ordinal: outcome.ordinal(),
    }
}

pub fn create_work() -> WorkAction {
    WorkAction::Create {
        work_id: WorkId::new(),
        access: None,
    }
}
