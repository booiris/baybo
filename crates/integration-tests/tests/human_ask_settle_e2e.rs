//! The turn prelude and the Resume door, over a session a restart left with an
//! unapplied ask: the actor hydrates a transcript whose tail is a dangling
//! `tool_use` and a ledger row for it. Every door settles the ask before its
//! own append, so the result lands adjacent to the row that raised it.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use baybo_agent::actor::{AgentMessage, CronDelivery};
use baybo_channels::{AgentEvent, AgentOutput};
use baybo_human_ask::test_support::MemoryHumanAskStore;
use baybo_integration_tests::AgentTestHarness;
use baybo_integration_tests::human_ask::{
    CALL_ID, GATED_TOOL, GatedWrite, WRITTEN, adjacent_result, reply, resume_turns,
    settlement_turns,
};
use baybo_llm::{ChatRequest, LlmResponse, TokenUsage};
use baybo_model::approval::ApprovalRequest;
use baybo_model::human_ask::{
    AskId, AskKind, AskPhase, AskRequest, AskResolution, Question, QuestionAnswer, QuestionRequest,
};
use baybo_model::{ApprovalDecision, ChatMessage, ContentBlock, ResourceAccess, TriggerKind};
use baybo_store::HumanAskRow;
use baybo_tools::{Tool, ToolManifest};
use baybo_turn::{ContentInput, TurnInput};
use chrono::Utc;
use parking_lot::Mutex;
use serde_json::json;

const DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
struct Fixture {
    harness: AgentTestHarness,
    runs: Arc<AtomicUsize>,
    applied_when_ran: Arc<Mutex<Option<bool>>>,
    ask_id: AskId,
}

fn seed_ask(
    session: &baybo_model::Session,
    ask_id: &AskId,
    call_id: &str,
    tool: &str,
    kind: AskKind,
    resolution: Option<AskResolution>,
    accesses: Vec<ResourceAccess>,
) -> HumanAskRow {
    let request = match kind {
        AskKind::Approval => AskRequest::Approval(ApprovalRequest {
            ask_id: ask_id.clone(),
            tool_call_id: call_id.to_string(),
            session_id: session.id.clone(),
            user_id: session.user.id.clone(),
            tool: tool.to_string(),
            accesses,
            params_preview: "{}".to_string(),
            description: None,
        }),
        AskKind::Question => AskRequest::Question(QuestionRequest {
            questions: vec![Question {
                header: "Auth".to_string(),
                question: "Which auth?".to_string(),
                options: Vec::new(),
                multi_select: false,
            }],
        }),
    };
    let now = Utc::now();
    HumanAskRow {
        ask_id: ask_id.clone(),
        session_id: session.id.clone(),
        channel: session.channel.clone(),
        tool_call_id: call_id.to_string(),
        turn_id: baybo_model::TurnId::new(),
        kind,
        phase: AskPhase::BeforeExecute,
        request,
        created_at: now,
        resolved_at: resolution.as_ref().map(|_| now),
        resolution,
        applied_at: None,
    }
}

/// What a restart leaves behind: `[user, assistant(tool_use)]` on the
/// transcript, an ask row for the call, and the turn that raised it.
async fn restarted(tool: &str, kind: AskKind, resolution: Option<AskResolution>) -> Fixture {
    let runs = Arc::new(AtomicUsize::new(0));
    let store_slot = Arc::new(std::sync::OnceLock::<Arc<MemoryHumanAskStore>>::new());
    let applied_when_ran = Arc::new(Mutex::new(None));
    let ask_id = AskId::new();
    let probe = GatedWrite::new(Arc::clone(&runs)).on_execute({
        let store = Arc::clone(&store_slot);
        let observed = Arc::clone(&applied_when_ran);
        let id = ask_id.clone();
        move || {
            *observed.lock() = Some(
                store
                    .get()
                    .expect("store wired")
                    .row(&id)
                    .is_some_and(|row| row.applied_at.is_some()),
            );
        }
    });
    let session = baybo_integration_tests::SessionBuilder::new().build();
    let row = seed_ask(
        &session,
        &ask_id,
        CALL_ID,
        tool,
        kind,
        resolution,
        probe.accessed_resources(&json!({})),
    );
    let transcript = vec![
        ChatMessage::system(vec![ContentBlock::Text(
            "You are Baybo, a test assistant.".to_string(),
        )]),
        ChatMessage::user(vec![ContentBlock::Text("write it".to_string())]),
        ChatMessage::assistant(vec![ContentBlock::ToolUse {
            id: CALL_ID.to_string(),
            name: tool.to_string(),
            input: json!({}),
            signature: None,
        }]),
    ];
    let manifest = probe.manifest();
    let harness = AgentTestHarness::builder()
        .session(session)
        .with_tool(Arc::new(probe), manifest)
        .with_channel_ask_gate()
        .with_seed_transcript(transcript)
        .with_seed_ask(row)
        .build();
    assert!(store_slot.set(Arc::clone(&harness.ask_store)).is_ok());
    harness
        .turn_lifecycle
        .start_turn(
            harness.session.id.clone(),
            TriggerKind::User,
            TurnInput::UserChat(ContentInput {
                content: vec![ContentBlock::Text("write it".to_string())],
            }),
            None,
        )
        .await
        .expect("seed the raising turn");
    Fixture {
        harness,
        runs,
        applied_when_ran,
        ask_id,
    }
}

/// A strict provider: every `tool_use` is answered by the very next message.
fn assert_paired(request: &ChatRequest) {
    let messages = &request.messages;
    for (i, message) in messages.iter().enumerate() {
        for block in &message.content {
            if let ContentBlock::ToolUse { id, .. } = block {
                let answered = messages.get(i + 1).is_some_and(|next| {
                    next.content.iter().any(|b| {
                        matches!(b, ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == id)
                    })
                });
                assert!(
                    answered,
                    "tool_use {id} is not answered next: {messages:#?}"
                );
            }
        }
    }
}

async fn stop(harness: AgentTestHarness) {
    tokio::time::timeout(STOP_TIMEOUT, harness.shutdown())
        .await
        .expect("actor stops");
}

#[tokio::test]
async fn a_new_message_abandons_a_dead_pending_ask_before_the_user_row() {
    let Fixture {
        mut harness,
        runs,
        ask_id,
        ..
    } = restarted(GATED_TOOL, AskKind::Approval, None).await;
    reply(&harness, "ok");
    harness.send_text("never mind").await.expect("send");
    harness.drain_outputs(DRAIN_TIMEOUT).await;

    let row = harness.ask_store.row(&ask_id).expect("row kept");
    assert_eq!(row.resolution, Some(AskResolution::Abandoned));
    assert!(row.applied_at.is_some());
    let result = adjacent_result(&harness).await;
    assert!(result.contains("withdrawn"), "{result}");
    assert!(
        !result.contains("interrupted by a crash"),
        "hydration must not fill a parked call: {result}"
    );
    assert_eq!(runs.load(Ordering::SeqCst), 0);
    assert_eq!(settlement_turns(&harness).await, 1);
    assert_eq!(resume_turns(&harness).await, 0, "nothing was answered");
    let requests = harness.stub_llm.captured_requests();
    assert_eq!(requests.len(), 1);
    assert_paired(&requests[0]);
    stop(harness).await;
}

#[tokio::test]
async fn an_approval_answered_before_the_message_executes_once_before_the_user_row() {
    let Fixture {
        mut harness,
        runs,
        applied_when_ran,
        ask_id,
    } = restarted(
        GATED_TOOL,
        AskKind::Approval,
        Some(AskResolution::Approval(ApprovalDecision::Approve)),
    )
    .await;
    reply(&harness, "ok");
    harness.send_text("and then?").await.expect("send");
    harness.drain_outputs(DRAIN_TIMEOUT).await;

    assert_eq!(
        runs.load(Ordering::SeqCst),
        1,
        "the approved call runs once"
    );
    assert_eq!(
        *applied_when_ran.lock(),
        Some(true),
        "the ask is stamped applied before the call runs"
    );
    let result = adjacent_result(&harness).await;
    assert!(result.contains(WRITTEN), "{result}");
    assert!(
        harness
            .ask_store
            .row(&ask_id)
            .expect("row")
            .applied_at
            .is_some()
    );
    let requests = harness.stub_llm.captured_requests();
    assert_eq!(requests.len(), 1);
    assert_paired(&requests[0]);
    stop(harness).await;
}

#[tokio::test]
async fn a_denied_answer_appends_the_human_denial() {
    let Fixture {
        mut harness,
        runs,
        ask_id,
        ..
    } = restarted(
        GATED_TOOL,
        AskKind::Approval,
        Some(AskResolution::Approval(ApprovalDecision::Deny)),
    )
    .await;
    reply(&harness, "ok");
    harness.send_text("next").await.expect("send");
    harness.drain_outputs(DRAIN_TIMEOUT).await;

    let result = adjacent_result(&harness).await;
    assert!(result.contains("said no"), "{result}");
    assert_eq!(runs.load(Ordering::SeqCst), 0);
    assert!(
        harness
            .ask_store
            .row(&ask_id)
            .expect("row")
            .applied_at
            .is_some()
    );
    stop(harness).await;
}

#[tokio::test]
async fn an_answered_question_lands_as_the_ask_user_result() {
    let Fixture {
        mut harness,
        ask_id,
        ..
    } = restarted(
        baybo_model::human_ask::ASK_USER_TOOL_NAME,
        AskKind::Question,
        Some(AskResolution::Answered(vec![QuestionAnswer {
            header: "Auth".to_string(),
            selected: vec!["JWT".to_string()],
            other: None,
        }])),
    )
    .await;
    reply(&harness, "ok");
    harness.send_text("next").await.expect("send");
    harness.drain_outputs(DRAIN_TIMEOUT).await;

    let result = adjacent_result(&harness).await;
    assert!(result.contains("JWT"), "{result}");
    assert!(
        harness
            .ask_store
            .row(&ask_id)
            .expect("row")
            .applied_at
            .is_some()
    );
    stop(harness).await;
}

#[tokio::test]
async fn a_cancelled_question_keeps_its_result_after_restart() {
    let Fixture { mut harness, .. } = restarted(
        baybo_model::human_ask::ASK_USER_TOOL_NAME,
        AskKind::Question,
        Some(AskResolution::Cancelled),
    )
    .await;
    reply(&harness, "ok");
    harness.send_text("next").await.expect("send");
    harness.drain_outputs(DRAIN_TIMEOUT).await;
    let result = adjacent_result(&harness).await;
    assert!(result.contains(r#"{"cancelled":true}"#), "{result}");
    stop(harness).await;
}

#[tokio::test]
async fn an_abandoned_question_reads_declined() {
    let Fixture { mut harness, .. } = restarted(
        baybo_model::human_ask::ASK_USER_TOOL_NAME,
        AskKind::Question,
        None,
    )
    .await;
    reply(&harness, "ok");
    harness.send_text("next").await.expect("send");
    harness.drain_outputs(DRAIN_TIMEOUT).await;

    let result = adjacent_result(&harness).await;
    assert!(result.contains("moved on without answering"), "{result}");
    stop(harness).await;
}

#[tokio::test]
async fn a_batch_of_messages_settles_first() {
    let Fixture { mut harness, .. } = restarted(GATED_TOOL, AskKind::Approval, None).await;
    reply(&harness, "ok");
    let message = |text: &str| baybo_channels::IncomingMessage {
        message: baybo_channels::Message {
            id: text.to_string(),
            session_id: harness.session.id.clone(),
            channel: harness.session.channel.clone(),
            sender: harness.session.user.clone(),
            content: vec![ContentBlock::Text(text.to_string())],
            timestamp: Utc::now(),
            reply_to: None,
            metadata: Default::default(),
        },
        platform_msg_id: String::new(),
        bot_id: String::new(),
    };
    let batch = vec![message("one"), message("two")];
    harness
        .mailbox
        .send(AgentMessage::UserInputBatch(batch))
        .await
        .expect("send batch");
    harness.drain_outputs(DRAIN_TIMEOUT).await;

    assert!(adjacent_result(&harness).await.contains("withdrawn"));
    assert_paired(&harness.stub_llm.captured_requests()[0]);
    stop(harness).await;
}

#[tokio::test]
async fn a_cron_fire_settles_before_its_prompt() {
    let Fixture { mut harness, .. } = restarted(GATED_TOOL, AskKind::Approval, None).await;
    reply(&harness, "ok");
    harness
        .mailbox
        .send(AgentMessage::CronTrigger {
            job_id: "job-1".to_string(),
            title: "job".to_string(),
            prompt: "do the thing".to_string(),
            delivery: CronDelivery::Channel,
            builtin: None,
        })
        .await
        .expect("send cron");
    harness.drain_outputs(DRAIN_TIMEOUT).await;

    assert!(adjacent_result(&harness).await.contains("withdrawn"));
    assert_paired(&harness.stub_llm.captured_requests()[0]);
    stop(harness).await;
}

#[tokio::test]
async fn an_issue_run_settles_before_its_brief() {
    let Fixture {
        mut harness, runs, ..
    } = restarted(
        GATED_TOOL,
        AskKind::Approval,
        Some(AskResolution::Approval(ApprovalDecision::Approve)),
    )
    .await;
    // An issue run is nobody's live chat: its LLM call does not stream.
    harness.stub_llm.push_response(LlmResponse {
        content: "ok".into(),
        content_blocks: vec![],
        tool_calls: vec![],
        usage: TokenUsage::default(),
        thinking: None,
    });
    harness
        .mailbox
        .send(AgentMessage::IssueRun {
            briefed_at: chrono::Utc::now(),
            run_id: baybo_model::IssueRunId::generate(),
            number: 1,
            brief: "fix it".to_string(),
            files: Vec::new(),
            checkout: "/tmp".to_string(),
        })
        .await
        .expect("send issue run");
    harness.drain_outputs(DRAIN_TIMEOUT).await;

    assert!(adjacent_result(&harness).await.contains(WRITTEN));
    assert_eq!(
        runs.load(Ordering::SeqCst),
        1,
        "executes once, under the Resume turn"
    );
    assert_paired(&harness.stub_llm.captured_requests()[0]);
    stop(harness).await;
}

#[tokio::test]
async fn compact_settles_before_the_summariser_reads_the_transcript() {
    let Fixture { mut harness, .. } = restarted(GATED_TOOL, AskKind::Approval, None).await;
    harness.stub_llm.push_response(LlmResponse {
        content: "summary of the conversation".into(),
        content_blocks: vec![],
        tool_calls: vec![],
        usage: TokenUsage::default(),
        thinking: None,
    });
    harness.send_text("/compact").await.expect("send");
    harness.drain_outputs(DRAIN_TIMEOUT).await;

    assert!(adjacent_result(&harness).await.contains("withdrawn"));
    assert_eq!(settlement_turns(&harness).await, 1);
    stop(harness).await;
}

#[tokio::test]
async fn the_resume_door_applies_the_answer_and_carries_on() {
    let Fixture {
        mut harness,
        runs,
        ask_id,
        ..
    } = restarted(
        GATED_TOOL,
        AskKind::Approval,
        Some(AskResolution::Approval(ApprovalDecision::Approve)),
    )
    .await;
    reply(&harness, "all done");
    harness
        .mailbox
        .send(AgentMessage::ResumeAsk {
            ask_id: ask_id.clone(),
        })
        .await
        .expect("send resume");
    let outputs = harness.drain_outputs(DRAIN_TIMEOUT).await;

    assert_eq!(runs.load(Ordering::SeqCst), 1);
    assert!(adjacent_result(&harness).await.contains(WRITTEN));
    assert_eq!(
        resume_turns(&harness).await,
        1,
        "one Resume turn, continued"
    );
    let requests = harness.stub_llm.captured_requests();
    assert_eq!(requests.len(), 1);
    assert_paired(&requests[0]);
    assert!(
        outputs.iter().any(|o: &AgentOutput| matches!(
            &o.event,
            AgentEvent::Message(m) if m.content.iter().any(|b| matches!(b, ContentBlock::Text(t) if t.contains("all done")))
        )),
        "the reply goes out: {outputs:#?}"
    );
    stop(harness).await;
}

#[tokio::test]
async fn the_resume_door_does_nothing_for_an_applied_ask() {
    let Fixture {
        mut harness,
        runs,
        ask_id,
        ..
    } = restarted(
        GATED_TOOL,
        AskKind::Approval,
        Some(AskResolution::Approval(ApprovalDecision::Approve)),
    )
    .await;
    reply(&harness, "first");
    harness.send_text("hello").await.expect("send");
    harness.drain_outputs(DRAIN_TIMEOUT).await;
    assert_eq!(runs.load(Ordering::SeqCst), 1);

    harness
        .mailbox
        .send(AgentMessage::ResumeAsk { ask_id })
        .await
        .expect("send resume");
    harness.drain_outputs(DRAIN_TIMEOUT).await;

    assert_eq!(runs.load(Ordering::SeqCst), 1, "never executes twice");
    assert_eq!(
        harness.stub_llm.captured_requests().len(),
        1,
        "no second LLM call"
    );
    assert_eq!(settlement_turns(&harness).await, 1, "the prelude's turn");
    assert_eq!(
        resume_turns(&harness).await,
        0,
        "and no Resume turn after it"
    );
    stop(harness).await;
}

#[tokio::test]
async fn a_session_with_nothing_unapplied_opens_no_resume_turn() {
    let mut harness = AgentTestHarness::builder().build();
    reply(&harness, "hi");
    harness.send_text("hello").await.expect("send");
    harness.drain_outputs(DRAIN_TIMEOUT).await;
    assert_eq!(resume_turns(&harness).await, 0);
    assert_eq!(settlement_turns(&harness).await, 0);
    stop(harness).await;
}

#[tokio::test(start_paused = true)]
async fn a_background_notification_settles_before_its_prompt() {
    let Fixture { mut harness, .. } = restarted(GATED_TOOL, AskKind::Approval, None).await;
    reply(&harness, "noted");
    harness
        .mailbox
        .send(AgentMessage::BackgroundJobFinished(Box::new(
            baybo_model::PendingBackgroundResult::subagent(
                "bg-1",
                "explorer",
                "find it",
                baybo_model::SessionId::from("child-1"),
                "found it",
                baybo_model::SubagentExitStatus::Completed,
            ),
        )))
        .await
        .expect("inject BackgroundJobFinished");
    harness.drain_outputs(DRAIN_TIMEOUT).await;

    assert!(adjacent_result(&harness).await.contains("withdrawn"));
    let requests = harness.stub_llm.captured_requests();
    assert_eq!(requests.len(), 1, "the notification turn ran");
    assert_paired(&requests[0]);
    stop(harness).await;
}

#[tokio::test]
async fn skill_env_approval_resumes_without_reprompting_and_does_not_cache() {
    assert_skill_env_resume(false).await;
}

#[tokio::test]
async fn skill_env_resume_refuses_expanded_requirements() {
    assert_skill_env_resume(true).await;
}

async fn assert_skill_env_resume(expanded: bool) {
    use baybo_skills::{AlwaysPass, SkillDefinition, SkillRegistry, SkillRequirements};
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("SKILL.md"), "# Secret Skill Body\n").expect("write skill");
    let skill_registry = Arc::new(SkillRegistry::new());
    skill_registry.register(SkillDefinition {
        name: "env-skill".to_string(),
        version: "1.0.0".to_string(),
        description: "needs PATH".to_string(),
        command: Some("env-skill".to_string()),
        agent_invocable: true,
        channels: vec![],
        argument_hint: None,
        prompt_template: "# Secret Skill Body\n".to_string(),
        allowed_tools: vec![],
        source: baybo_model::ArtifactSource::Workspace,
        trust_level: baybo_model::TrustLevel::Trusted,
        requirements: SkillRequirements {
            required_bins: vec![],
            required_env: if expanded {
                vec!["PATH".into(), "HOME".into()]
            } else {
                vec!["PATH".into()]
            },
            required_models: vec![],
        },
        token_budget_hint: 0,
        source_path: Some(dir.path().to_path_buf()),
        linked_files: Default::default(),
    });
    let (skill_tool, skill_manifest) =
        baybo_skills::tools::build(skill_registry, Arc::new(AlwaysPass));

    let session = baybo_integration_tests::SessionBuilder::new().build();
    let ask_id = AskId::new();
    let now = Utc::now();
    let row = HumanAskRow {
        ask_id: ask_id.clone(),
        session_id: session.id.clone(),
        channel: session.channel.clone(),
        tool_call_id: CALL_ID.to_string(),
        turn_id: baybo_model::TurnId::new(),
        kind: AskKind::Approval,
        phase: AskPhase::BeforeExecute,
        request: AskRequest::Approval(ApprovalRequest {
            ask_id: ask_id.clone(),
            tool_call_id: CALL_ID.to_string(),
            session_id: session.id.clone(),
            user_id: session.user.id.clone(),
            tool: baybo_skills::tools::SKILL_TOOL_NAME.to_string(),
            accesses: vec![ResourceAccess::Env {
                vars: vec!["PATH".to_string()],
            }],
            params_preview: "Skill 'env-skill' env vars: PATH".to_string(),
            description: None,
        }),
        created_at: now,
        resolved_at: Some(now),
        resolution: Some(AskResolution::Approval(ApprovalDecision::ApproveAlways)),
        applied_at: None,
    };
    let transcript = vec![
        ChatMessage::system(vec![ContentBlock::Text(
            "You are Baybo, a test assistant.".to_string(),
        )]),
        ChatMessage::user(vec![ContentBlock::Text("load env-skill".to_string())]),
        ChatMessage::assistant(vec![ContentBlock::ToolUse {
            id: CALL_ID.to_string(),
            name: baybo_skills::tools::SKILL_TOOL_NAME.to_string(),
            input: json!({ "skill": "env-skill" }),
            signature: None,
        }]),
    ];

    let mut harness = AgentTestHarness::builder()
        .session(session)
        .with_tool(skill_tool, skill_manifest)
        .with_channel_ask_gate()
        .with_seed_transcript(transcript)
        .with_seed_ask(row)
        .build();
    harness
        .turn_lifecycle
        .start_turn(
            harness.session.id.clone(),
            TriggerKind::User,
            TurnInput::UserChat(ContentInput {
                content: vec![ContentBlock::Text("load env-skill".to_string())],
            }),
            None,
        )
        .await
        .expect("seed raising turn");

    reply(&harness, "loaded env-skill");
    harness
        .mailbox
        .send(AgentMessage::ResumeAsk {
            ask_id: ask_id.clone(),
        })
        .await
        .expect("send resume");
    harness.drain_outputs(DRAIN_TIMEOUT).await;

    let result = adjacent_result(&harness).await;
    if expanded {
        assert!(!result.contains("Secret Skill Body"));
        assert!(result.contains("approval requirements changed"), "{result}");
    } else {
        assert!(result.contains("Secret Skill Body"), "{result}");
    }
    assert_eq!(
        harness.ask_store.rows().len(),
        1,
        "no second ask raised during resume"
    );
    let stored_session = harness
        .session_store
        .get(&harness.session.id)
        .await
        .expect("load session")
        .expect("session exists");
    assert!(
        stored_session.state.approved_resources.is_empty(),
        "ApproveAlways on resumed uncached Skill env must not persist to session cache"
    );
    stop(harness).await;
}

#[tokio::test]
async fn during_execute_unsandboxed_retry_resumes_straight_to_unsandboxed_and_does_not_cache() {
    use baybo_tools::builtin::bash::BashTool;
    use baybo_tools::builtin::permission::{LivePermissionMode, PermissionMode};

    let home = tempfile::tempdir().expect("tempdir");
    let paths = baybo_workspace::WorkspacePaths::new(home.path().join(".baybo"));
    std::fs::create_dir_all(paths.work_dir()).expect("work dir");

    // Manual mode proves Resume dispatches `DuringExecuteResumer::resume_during_execute`
    // (skipping `pre_execute_ask`) rather than re-running the normal pre-execute gate.
    let bash = Arc::new(
        BashTool::new(paths, baybo_process::ProcessManager::transient())
            .with_permission_handle(Arc::new(LivePermissionMode::new(PermissionMode::Manual))),
    );
    let bash_manifest = ToolManifest {
        name: "Bash".to_string(),
        description: "bash".to_string(),
        trust_level: baybo_model::TrustLevel::Trusted,
        parameters_schema: json!({"type": "object", "properties": {}}),
        capabilities: vec![baybo_tools::ToolCapability::ExecCommand],
        channels: Vec::new(),
    };

    let session = baybo_integration_tests::SessionBuilder::new().build();
    let ask_id = AskId::new();
    let now = Utc::now();
    let cmd = "printf 'unsandboxed-resume-ok\\n'";
    let row = HumanAskRow {
        ask_id: ask_id.clone(),
        session_id: session.id.clone(),
        channel: session.channel.clone(),
        tool_call_id: CALL_ID.to_string(),
        turn_id: baybo_model::TurnId::new(),
        kind: AskKind::Approval,
        phase: AskPhase::DuringExecuteResumable,
        request: AskRequest::Approval(ApprovalRequest {
            ask_id: ask_id.clone(),
            tool_call_id: CALL_ID.to_string(),
            session_id: session.id.clone(),
            user_id: session.user.id.clone(),
            tool: "Bash".to_string(),
            accesses: vec![ResourceAccess::ExecCommand {
                command: cmd.to_string(),
            }],
            params_preview: "Sandboxed Bash failed".to_string(),
            description: None,
        }),
        created_at: now,
        resolved_at: Some(now),
        resolution: Some(AskResolution::Approval(ApprovalDecision::ApproveAlways)),
        applied_at: None,
    };
    let transcript = vec![
        ChatMessage::system(vec![ContentBlock::Text(
            "You are Baybo, a test assistant.".to_string(),
        )]),
        ChatMessage::user(vec![ContentBlock::Text("run command".to_string())]),
        ChatMessage::assistant(vec![ContentBlock::ToolUse {
            id: CALL_ID.to_string(),
            name: "Bash".to_string(),
            input: json!({ "command": cmd }),
            signature: None,
        }]),
    ];

    let mut harness = AgentTestHarness::builder()
        .session(session)
        .with_tool(bash, bash_manifest)
        .with_channel_ask_gate()
        .with_seed_transcript(transcript)
        .with_seed_ask(row)
        .build();
    harness
        .turn_lifecycle
        .start_turn(
            harness.session.id.clone(),
            TriggerKind::User,
            TurnInput::UserChat(ContentInput {
                content: vec![ContentBlock::Text("run command".to_string())],
            }),
            None,
        )
        .await
        .expect("seed raising turn");

    reply(&harness, "ran unsandboxed");
    harness
        .mailbox
        .send(AgentMessage::ResumeAsk {
            ask_id: ask_id.clone(),
        })
        .await
        .expect("send resume");
    harness.drain_outputs(DRAIN_TIMEOUT).await;

    let result = adjacent_result(&harness).await;
    assert!(
        result.contains("unsandboxed-resume-ok") && result.contains("sandbox_escalation"),
        "resumed DuringExecuteResumable approval must execute unsandboxed with escalation note: {result}"
    );
    assert_eq!(
        harness.ask_store.rows().len(),
        1,
        "no second ask raised during resume"
    );
    let stored_session = harness
        .session_store
        .get(&harness.session.id)
        .await
        .expect("load session")
        .expect("session exists");
    assert!(
        stored_session.state.approved_resources.is_empty(),
        "ApproveAlways on resumed unsandboxed retry must not persist to session cache"
    );
    stop(harness).await;
}

mod dispatch {
    use super::*;
    use baybo_integration_tests::human_ask::transcript;
    use baybo_tools::{ToolConcurrency, ToolContext, ToolOutput};
    use tokio::sync::{mpsc, oneshot};

    const PROBE: &str = "settlement_probe";
    #[derive(Debug)]
    struct StartedCall {
        id: String,
        release: oneshot::Sender<()>,
        finished: oneshot::Receiver<()>,
    }
    struct Probe {
        started: mpsc::UnboundedSender<StartedCall>,
        concurrency: ToolConcurrency,
    }

    #[async_trait::async_trait]
    impl Tool for Probe {
        fn name(&self) -> &str {
            PROBE
        }
        fn description(&self) -> String {
            "wait for the test to release this call".into()
        }
        fn parameters_schema(&self) -> serde_json::Value {
            json!({"type":"object","properties":{"id":{"type":"string"}, "ask":{"type":"boolean"}}})
        }
        fn concurrency(&self) -> ToolConcurrency {
            self.concurrency
        }
        async fn execute(
            &self,
            params: serde_json::Value,
            ctx: &ToolContext,
        ) -> baybo_tools::Result<ToolOutput> {
            let id = params["id"].as_str().expect("call id").to_owned();
            let (release, wait) = oneshot::channel();
            let (done, finished) = oneshot::channel();
            self.started
                .send(StartedCall {
                    id: id.clone(),
                    release,
                    finished,
                })
                .expect("report start");
            wait.await.expect("test releases the call");
            if params["ask"] == true {
                ctx.approval
                    .as_ref()
                    .expect("attended turn")
                    .request_uncached(
                        PROBE,
                        &ctx.session_id,
                        &ctx.user,
                        vec![ResourceAccess::WriteFile {
                            path: "/tmp/nested".into(),
                        }],
                        id.clone(),
                    )
                    .await;
            }
            let _ = done.send(());
            Ok(ToolOutput::Text(id))
        }
    }

    fn batch(
        decisions: &[(&str, ApprovalDecision)],
        nested: bool,
        concurrency: ToolConcurrency,
    ) -> (AgentTestHarness, mpsc::UnboundedReceiver<StartedCall>) {
        let session = baybo_integration_tests::SessionBuilder::new().build();
        let (tx, started) = mpsc::unbounded_channel();
        let probe = Probe {
            started: tx,
            concurrency,
        };
        let manifest = ToolManifest {
            name: PROBE.into(),
            description: probe.description(),
            parameters_schema: probe.parameters_schema(),
            trust_level: baybo_model::TrustLevel::Trusted,
            capabilities: vec![],
            channels: vec![],
        };
        let mut builder = AgentTestHarness::builder()
            .with_tool(Arc::new(probe), manifest)
            .with_channel_ask_gate();
        let mut uses = Vec::new();
        let turn_id = baybo_model::TurnId::new();
        for &(id, decision) in decisions {
            let mut row = seed_ask(
                &session,
                &AskId::new(),
                id,
                PROBE,
                AskKind::Approval,
                Some(AskResolution::Approval(decision)),
                vec![],
            );
            row.turn_id = turn_id;
            builder = builder.with_seed_ask(row);
            uses.push(ContentBlock::ToolUse {
                id: id.into(),
                name: PROBE.into(),
                input: json!({"id":id,"ask":nested}),
                signature: None,
            });
        }
        let transcript = vec![
            ChatMessage::user(vec![ContentBlock::Text("run the batch".into())]),
            ChatMessage::assistant(uses),
        ];
        (
            builder
                .session(session)
                .with_seed_transcript(transcript)
                .build(),
            started,
        )
    }

    async fn next_call(started: &mut mpsc::UnboundedReceiver<StartedCall>) -> StartedCall {
        tokio::time::timeout(STOP_TIMEOUT, started.recv())
            .await
            .expect("call starts before its siblings finish")
            .expect("start event")
    }

    async fn stop_current(harness: &AgentTestHarness) {
        let turns = harness
            .turn_lifecycle
            .list_active_chat_turns_by_session(&harness.session.id)
            .await
            .unwrap();
        let [turn] = turns.as_slice() else {
            panic!("expected one active turn")
        };
        harness
            .turn_lifecycle
            .cancel(&turn.id, baybo_turn::CancelReason::UserStopped, vec![])
            .await
            .unwrap();
    }

    async fn results(harness: &AgentTestHarness) -> Vec<(String, String)> {
        transcript(harness)
            .await
            .into_iter()
            .flat_map(|row| row.content)
            .filter_map(|block| match block {
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    ..
                } => Some((tool_use_id, content.to_string())),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn approved_siblings_overlap_and_results_keep_ledger_order() {
        use ApprovalDecision::{Approve, Deny};
        let (mut harness, mut started) = batch(
            &[("first", Approve), ("denied", Deny), ("last", Approve)],
            false,
            ToolConcurrency::Concurrent,
        );
        reply(&harness, "done");
        harness.send_text("continue").await.unwrap();
        let a = next_call(&mut started).await;
        let b = next_call(&mut started).await;
        let (first, last) = if a.id == "first" { (a, b) } else { (b, a) };
        assert_eq!((first.id.as_str(), last.id.as_str()), ("first", "last"));
        last.release.send(()).unwrap();
        tokio::time::timeout(STOP_TIMEOUT, last.finished)
            .await
            .expect("last completes before first")
            .unwrap();
        first.release.send(()).unwrap();
        harness.drain_outputs(DRAIN_TIMEOUT).await;
        let rows = results(&harness).await;
        assert_eq!(
            rows.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(),
            ["first", "denied", "last"]
        );
        assert!(rows[1].1.contains(baybo_model::TOOL_DENIED_PREFIX));
        assert!(
            harness
                .ask_store
                .rows()
                .iter()
                .all(|row| row.applied_at.is_some())
        );
        stop(harness).await;
    }

    #[tokio::test]
    async fn stop_drops_a_reexecuted_tool_that_ignores_its_token() {
        let (mut harness, mut started) = batch(
            &[(CALL_ID, ApprovalDecision::Approve)],
            false,
            ToolConcurrency::Concurrent,
        );
        let id = harness.ask_store.rows()[0].ask_id.clone();
        harness
            .mailbox
            .send(AgentMessage::ResumeAsk { ask_id: id })
            .await
            .unwrap();
        let mut call = next_call(&mut started).await;
        stop_current(&harness).await;
        tokio::time::timeout(STOP_TIMEOUT, call.release.closed())
            .await
            .expect("stop drops the tool");
        harness.drain_outputs(DRAIN_TIMEOUT).await;
        let rows = results(&harness).await;
        assert_eq!(rows.len(), 1);
        assert!(
            rows[0]
                .1
                .contains(baybo_context::prompts::cancelled_turn::TOOL_RESULT_BODY)
        );
        stop(harness).await;
    }

    #[tokio::test]
    async fn shutdown_keeps_an_approval_waiting_for_exclusive_permits_unapplied() {
        use ApprovalDecision::Approve;
        let (mut harness, mut started) = batch(
            &[("first", Approve), ("second", Approve)],
            false,
            ToolConcurrency::Exclusive,
        );
        harness.send_text("continue").await.unwrap();
        let running = next_call(&mut started).await;
        let asks = harness.ask_store.clone();
        stop(harness).await;
        assert!(started.try_recv().is_err());
        let rows = asks.rows();
        assert_eq!(rows.len(), 2);
        for row in rows {
            assert_eq!(row.applied_at.is_some(), row.tool_call_id == running.id);
        }
    }

    async fn nested_ask() -> (AgentTestHarness, AskId) {
        let (mut harness, mut started) = batch(
            &[(CALL_ID, ApprovalDecision::Approve)],
            true,
            ToolConcurrency::Concurrent,
        );
        harness.send_text("continue").await.unwrap();
        next_call(&mut started).await.release.send(()).unwrap();
        let queue = harness.ask_queues.get_or_create(&harness.session.channel);
        let id = tokio::time::timeout(STOP_TIMEOUT, async {
            loop {
                if let Some(row) = harness
                    .ask_store
                    .rows()
                    .into_iter()
                    .find(|row| row.is_pending())
                    && queue.contains(&row.ask_id)
                {
                    break row.ask_id;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("during-execute ask is live");
        (harness, id)
    }

    #[tokio::test]
    async fn stop_claims_the_during_execute_ask_of_a_reexecuted_call() {
        let (mut harness, id) = nested_ask().await;
        stop_current(&harness).await;
        harness.drain_outputs(DRAIN_TIMEOUT).await;
        let row = harness.ask_store.row(&id).unwrap();
        assert_eq!(row.resolution, Some(AskResolution::Abandoned));
        assert!(row.applied_at.is_some());
        assert_eq!(results(&harness).await.len(), 1);
        stop(harness).await;
    }

    #[tokio::test]
    async fn shutdown_drops_the_reexecution_and_leaves_its_live_ask_pending() {
        let (harness, id) = nested_ask().await;
        let asks = harness.ask_store.clone();
        let store = harness.session_store.clone();
        let session_id = harness.session.id.clone();
        stop(harness).await;
        let row = asks.row(&id).unwrap();
        assert!(row.is_pending() && row.applied_at.is_none());
        let rows = store
            .load_session_messages_with_supersede(&session_id)
            .await
            .unwrap();
        assert!(
            !rows
                .iter()
                .flat_map(|r| &r.message.content)
                .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
        );
    }
}
