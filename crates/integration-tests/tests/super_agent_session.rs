//! Local SuperAgentSession boundary on file SQLite with a real Actor. Intake and the scheduler are separate.
use std::time::Duration;

use baybo_agent::actor::AgentMessage;
use baybo_integration_tests::AgentTestHarness;
use baybo_model::{
    ChannelType, ChatMessage, ContentBlock, ControlEventKind, SessionId, TriggerSource, User,
};
use baybo_session::SessionManager;
use baybo_storage::Store;
use chrono::Utc;

const OWNER: &str = "owner";

fn sessions(db: &Store) -> SessionManager {
    SessionManager::new(db.session.clone(), db.session_folder.clone())
}

#[tokio::test]
async fn super_agent_session_rejects_direct_actor_input_chat_control_and_unscoped_user_writes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gateway.db");
    let id = SessionId::from("opaque");
    let db = Store::open(&path).await.unwrap();
    let manager = sessions(&db);
    let session = manager
        .get_or_create_super_agent_session(&id, OWNER)
        .await
        .unwrap();
    assert!(session.is_super_agent_session_for(OWNER));
    assert!(!session.trigger.is_chat_conversation());
    assert!(
        manager
            .get_or_create_super_agent_session(&id, "other")
            .await
            .is_err()
    );
    assert!(manager.lookup_for_chat(&id).await.is_err());
    assert!(manager.ensure_chat_control(&id).await.is_err());
    assert!(
        manager
            .get_or_create(&id, session.user.clone(), ChannelType::owner())
            .await
            .is_err()
    );
    assert!(
        manager
            .create_session_with_trigger(
                session.user.clone(),
                session.channel.clone(),
                session.trigger.clone()
            )
            .await
            .is_err()
    );
    assert!(manager.set_last_model(&id, Some("other")).await.is_err());
    assert!(manager.history(&id).await.is_err());
    assert!(manager.full_transcript(&id).await.is_err());
    assert!(manager.ordinary_history(&id).await.is_err());
    for (channel, owner) in [(ChannelType::owner(), "other"), (ChannelType::tui(), OWNER)] {
        assert!(manager.chat_history(&id, &channel, owner).await.is_err());
    }
    let history = manager
        .chat_history(&id, &ChannelType::owner(), OWNER)
        .await
        .unwrap()
        .unwrap();
    assert!(history.since(-1, 1).await.unwrap().is_empty());
    assert!(history.tail(None, 1).await.unwrap().is_empty());
    for message in [
        ChatMessage::user,
        ChatMessage::user_interjection,
        ChatMessage::super_agent_input,
        ChatMessage::work_notification,
    ] {
        let input = message(vec![ContentBlock::Text("unrequested".into())]);
        assert!(manager.append_session_message(&id, &input).await.is_err());
    }
    let unsolicited = ChatMessage::assistant(vec![ContentBlock::Text("unrequested".into())]);
    assert!(
        manager
            .append_session_message_idempotent(&id, "fake", &unsolicited)
            .await
            .is_err()
    );
    assert!(
        manager
            .append_control_event(
                &id,
                -1,
                ControlEventKind::Command,
                "/stop",
                Utc::now(),
                "client"
            )
            .await
            .is_err()
    );

    let mut stale = session.clone();
    stale.trigger = TriggerSource::User;
    stale.user.id = "other".into();
    db.session.save(&stale).await.unwrap();
    assert!(
        manager
            .get(&id)
            .await
            .unwrap()
            .unwrap()
            .is_super_agent_session_for(OWNER)
    );

    let mut harness = AgentTestHarness::builder()
        .session(session)
        .with_store(db)
        .build();
    harness.send_text("run this").await.unwrap();
    harness.send_text("/stop").await.unwrap();
    harness.mailbox.send(AgentMessage::ActorStop).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while !harness.supervisor.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(harness.stub_llm.captured_requests().is_empty());
    assert!(
        harness
            .turn_lifecycle
            .list_by_session(&id, None)
            .await
            .unwrap()
            .is_empty()
    );
    harness.shutdown().await;
    drop(manager);

    let reopened = Store::open(&path).await.unwrap();
    let manager = sessions(&reopened);
    assert!(
        manager
            .get(&id)
            .await
            .unwrap()
            .unwrap()
            .is_super_agent_session_for(OWNER)
    );
    assert_eq!(manager.latest_session_ordinal(&id).await.unwrap(), None);
    assert!(manager.list_control_events(&id).await.unwrap().is_empty());
}

#[tokio::test]
async fn concurrent_first_chat_and_super_agent_session_binding_has_one_winner_across_connections() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gateway.db");
    let chat = sessions(&Store::open(&path).await.unwrap());
    let delivery = sessions(&Store::open(&path).await.unwrap());
    let user = User {
        id: OWNER.into(),
        channel: ChannelType::owner(),
        name: None,
    };
    let id = SessionId::from("contended");
    let (a, b) = tokio::join!(
        chat.get_or_create(&id, user, ChannelType::owner()),
        delivery.get_or_create_super_agent_session(&id, OWNER)
    );
    assert_ne!(a.is_ok(), b.is_ok());
    let saved = chat.get(&id).await.unwrap().unwrap();
    assert_eq!(saved.is_super_agent_session_for(OWNER), b.is_ok());
    assert_eq!(saved.trigger == TriggerSource::User, a.is_ok());
    assert_eq!(chat.ensure_chat_control(&id).await.is_ok(), a.is_ok());
}
