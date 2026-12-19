use std::sync::Arc;

use baybo_model::{IssueId, ProjectId};
use baybo_project::{NewProject, ProjectManager};
use baybo_tools::{Tool, ToolContext, ToolError, ToolManifest, ToolOutput, ToolTriggerScope};
use baybo_workspace::WorkspacePaths;
use serde_json::{Value, json};

struct Fixture {
    manager: Arc<ProjectManager>,
    tools: Vec<(Arc<dyn Tool>, ToolManifest)>,
    paths: WorkspacePaths,
    _workspace: tempfile::TempDir,
}

async fn fixture() -> Fixture {
    let workspace = tempfile::tempdir().expect("tempdir");
    let paths = WorkspacePaths::new(workspace.path().to_path_buf());
    tokio::fs::create_dir_all(paths.work_dir())
        .await
        .expect("work dir");
    let store = baybo_storage::Store::open(workspace.path().join("storage.db"))
        .await
        .expect("store");
    let manager = Arc::new(ProjectManager::new(
        Arc::clone(&store.project),
        Arc::clone(&store.agent_profile),
        Arc::clone(&store.blob),
        paths.clone(),
        Arc::new(baybo_project::NoopProjectEvents),
        baybo_project::no_dispatch(),
        baybo_project::no_stopper(),
    ));
    Fixture {
        tools: baybo_project::tools::agent_tools(Arc::clone(&manager)),
        manager,
        paths,
        _workspace: workspace,
    }
}

impl Fixture {
    fn tool(&self, name: &str) -> &Arc<dyn Tool> {
        &self
            .tools
            .iter()
            .find(|(tool, _)| tool.name() == name)
            .unwrap_or_else(|| panic!("no {name} tool"))
            .0
    }

    /// A project-linked cron fire: the production board-wide context for
    /// these tools when the caller is not working from inside one card.
    fn ctx(&self, project: &ProjectId, agent: &baybo_model::AgentProfileId) -> ToolContext {
        ToolContext {
            session_trigger: baybo_model::TriggerSource::Cron(baybo_model::CronTrigger {
                cron_job_id: "project-tools-test".to_owned(),
                origin_session_id: None,
                conversation: false,
                job_title: None,
                project_id: Some(project.clone()),
            }),
            agent_id: agent.clone(),
            workspace_paths: self.paths.clone(),
            ..ToolContext::for_test()
        }
    }

    /// A session working one card. The issue must be a real one on this
    /// board: a run's session is minted from a row, and a context naming a
    /// card the board does not have is a world that cannot happen.
    fn ctx_on(
        &self,
        project: &ProjectId,
        agent: &baybo_model::AgentProfileId,
        issue: &baybo_store::project::IssueRow,
    ) -> ToolContext {
        ToolContext {
            session_trigger: baybo_model::TriggerSource::Issue(baybo_model::IssueTrigger {
                project_id: project.clone(),
                issue_id: issue.id.clone(),
                number: issue.number,
            }),
            ..self.ctx(project, agent)
        }
    }

    async fn call(&self, name: &str, ctx: &ToolContext, params: Value) -> Value {
        match self.tool(name).execute(params, ctx).await {
            Ok(ToolOutput::Json(v)) => v,
            other => panic!("{name} did not return json: {other:?}"),
        }
    }

    async fn refuse(&self, name: &str, ctx: &ToolContext, params: Value) -> String {
        match self.tool(name).execute(params, ctx).await {
            Err(e) => e.to_string(),
            Ok(out) => panic!("{name} should have refused, got {out:?}"),
        }
    }

    /// A board that starts only what a tool call asks it to: these tests are
    /// about the tools, and the driver would otherwise promote their cards
    /// out of Todo between one assertion and the next.
    async fn open(&self, name: &str) -> (ProjectId, baybo_model::AgentProfileId) {
        let project = self
            .manager
            .create_project(NewProject {
                name: name.to_owned(),
                description: String::new(),
                workdir: None,
                daily_budget: None,
                daily_budget_tokens: None,
                max_parallel_issue_runs: Some(0),
                agents_may_merge: false,
            })
            .await
            .expect("create project");
        let lead = self.manager.team(&project.id).await.expect("team")[0]
            .id
            .clone();
        (project.id, lead)
    }
}

#[tokio::test]
async fn every_board_tool_is_scoped_to_its_own_session() {
    let f = fixture().await;
    let (mine, lead) = f.open("mine").await;
    let (theirs, _) = f.open("theirs").await;
    f.manager
        .create_issue(
            &theirs,
            baybo_store::project::IssueActor::User,
            baybo_project::NewIssueRequest {
                title: "somebody else's card".to_owned(),
                description: String::new(),
                attachments: Vec::new(),
                status: baybo_store::project::IssueStatus::Backlog,
                priority: baybo_store::project::IssuePriority::None,
                assignee: None,
                parent: None,
                stage: 0,
                source_key: None,
                filed_from: None,
            },
        )
        .await
        .expect("their issue")
        .into_issue();

    let ctx = f.ctx(&mine, &lead);
    let listed = f.call("IssueList", &ctx, json!({})).await;
    assert_eq!(listed["count"], 0);
    let err = f.refuse("IssueGet", &ctx, json!({ "number": 1 })).await;
    assert!(err.contains("issue #1"), "{err}");

    for (tool, _) in &f.tools {
        assert_eq!(
            tool.trigger_scope(),
            ToolTriggerScope::ProjectBoard,
            "{} must be board-scoped",
            tool.name()
        );
    }
    let stray = ToolContext::for_test();
    for (tool, _) in &f.tools {
        let err = tool
            .execute(
                json!({ "number": 1, "text": "x", "title": "x", "name": "x", "role": "x" }),
                &stray,
            )
            .await
            .expect_err(tool.name());
        assert!(
            err.to_string().contains("does not belong to a project"),
            "{}: {err}",
            tool.name()
        );
    }
}

#[tokio::test]
async fn an_agent_opens_assigns_and_starts_work_by_handle() {
    let f = fixture().await;
    let (project, lead) = f.open("Work").await;
    let ctx = f.ctx(&project, &lead);

    let hired = f
        .call(
            "ProjectAgentCreate",
            &ctx,
            json!({ "name": "test-engineer", "role": "Writes the tests." }),
        )
        .await;
    assert_eq!(hired["handle"], "@test-engineer");

    let created = f
        .call(
            "IssueCreate",
            &ctx,
            json!({
                "title": "Cover the parser",
                "description": "It has no tests at all.",
                "priority": "high",
            }),
        )
        .await;
    assert_eq!(created["number"], 1);
    assert_eq!(created["status"], "backlog");
    assert!(created.get("assignee").is_none());

    let started = f
        .call(
            "IssueUpdate",
            &ctx,
            json!({ "number": 1, "assignee": "@test-engineer", "status": "in_progress" }),
        )
        .await;
    assert_eq!(started["status"], "in_progress");
    assert_eq!(started["assignee"], "@test-engineer");
    assert_eq!(
        f.manager.active_runs(&project).await.expect("runs").len(),
        1,
        "a card reaching In Progress with somebody on it starts them"
    );

    let team = f.manager.team(&project).await.expect("team");
    let hire = team
        .iter()
        .find(|row| {
            row.team
                .as_ref()
                .is_some_and(|t| t.handle.as_str() == "test-engineer")
        })
        .expect("the hire is on the team");
    assert_eq!(hire.hired_by.as_ref(), Some(&lead));
}

#[tokio::test]
async fn a_handle_that_is_not_on_this_board_does_not_resolve() {
    let f = fixture().await;
    let (mine, lead) = f.open("mine").await;
    let (theirs, _) = f.open("theirs").await;
    f.manager
        .hire(&theirs, member("outsider"), None)
        .await
        .expect("hire");

    let ctx = f.ctx(&mine, &lead);
    f.call("IssueCreate", &ctx, json!({ "title": "work" }))
        .await;
    for handle in ["@outsider", "@nobody"] {
        let err = f
            .refuse(
                "IssueUpdate",
                &ctx,
                json!({ "number": 1, "assignee": handle }),
            )
            .await;
        assert!(err.contains("no agent"), "{handle}: {err}");
    }
}

#[tokio::test]
async fn a_comment_says_whether_anybody_will_read_it() {
    let f = fixture().await;
    let (project, lead) = f.open("Talking").await;
    let ctx = f.ctx(&project, &lead);
    f.call(
        "ProjectAgentCreate",
        &ctx,
        json!({ "name": "dev", "role": "Codes." }),
    )
    .await;
    f.call("IssueCreate", &ctx, json!({ "title": "unowned" }))
        .await;

    let recorded = f
        .call(
            "IssueComment",
            &ctx,
            json!({ "number": 1, "text": "somebody should look at this" }),
        )
        .await;
    assert!(
        recorded["delivery"]
            .as_str()
            .expect("delivery")
            .contains("recorded only"),
        "{recorded}"
    );

    f.call(
        "IssueUpdate",
        &ctx,
        json!({ "number": 1, "assignee": "@dev", "status": "todo" }),
    )
    .await;
    let delivered = f
        .call(
            "IssueComment",
            &ctx,
            json!({ "number": 1, "text": "start with the parser" }),
        )
        .await;
    assert!(
        delivered["delivery"]
            .as_str()
            .expect("delivery")
            .contains("woken"),
        "{delivered}"
    );
    assert_eq!(
        f.manager.active_runs(&project).await.expect("runs").len(),
        1
    );

    let merged = f
        .call(
            "IssueComment",
            &ctx,
            json!({ "number": 1, "text": "and then the lexer" }),
        )
        .await;
    assert!(
        merged["delivery"]
            .as_str()
            .expect("delivery")
            .contains("already queued"),
        "{merged}"
    );
    assert_eq!(
        f.manager.active_runs(&project).await.expect("runs").len(),
        1
    );
}

#[tokio::test]
async fn a_read_returns_the_card_and_what_has_been_said_on_it() {
    let f = fixture().await;
    let (project, lead) = f.open("Reading").await;
    let ctx = f.ctx(&project, &lead);
    f.call(
        "IssueCreate",
        &ctx,
        json!({ "title": "Fix the leak", "description": "Under load." }),
    )
    .await;
    f.call(
        "IssueComment",
        &ctx,
        json!({ "number": 1, "text": "reproduced it" }),
    )
    .await;

    let issue = f.call("IssueGet", &ctx, json!({ "number": 1 })).await;
    assert_eq!(issue["title"], "Fix the leak");
    assert_eq!(issue["description"], "Under load.");
    let timeline = issue["timeline"].as_array().expect("timeline");
    assert_eq!(timeline[0]["event"], "opened the issue");
    assert_eq!(timeline[0]["by"], "@lead");
    assert_eq!(timeline.last().expect("entry")["event"], "reproduced it");
}

/// Three tools, one vocabulary. Each of these spellings was refused by at
/// least one of them before: `IssueList` took only "unassigned",
/// `IssueUpdate` only "" and "none", and `IssueCreate` guarded nothing at all.
#[tokio::test]
async fn every_issue_tool_takes_every_word_for_nobody() {
    let f = fixture().await;
    let (project, lead) = f.open("Vocabulary").await;
    let ctx = f.ctx(&project, &lead);
    f.call(
        "ProjectAgentCreate",
        &ctx,
        json!({ "name": "dev", "role": "Codes." }),
    )
    .await;

    // Create: a sentinel means nobody, not a handle to look up.
    for (n, word) in ["none", "unassigned", "nobody", ""].iter().enumerate() {
        let created = f
            .call(
                "IssueCreate",
                &ctx,
                json!({ "title": format!("open {n}"), "assignee": word, "key": format!("open-{n}") }),
            )
            .await;
        assert!(
            created["assignee"].is_null(),
            "IssueCreate with {word:?} must leave the card unassigned: {created}"
        );
    }

    // List: every sentinel filters to the unassigned set...
    for word in ["none", "unassigned", "nobody"] {
        let listed = f.call("IssueList", &ctx, json!({ "assignee": word })).await;
        assert_eq!(listed["count"], 4, "IssueList with {word:?}: {listed}");
    }
    // ...and an empty one asks nothing, which is what every logged `""` meant.
    f.call(
        "IssueCreate",
        &ctx,
        json!({ "title": "taken", "assignee": "@dev", "key": "taken" }),
    )
    .await;
    let unfiltered = f.call("IssueList", &ctx, json!({ "assignee": "" })).await;
    assert_eq!(
        unfiltered["count"], 5,
        "an empty assignee filter excludes nothing: {unfiltered}"
    );

    // Update: the same words take whoever is on it off.
    let taken = f
        .call("IssueList", &ctx, json!({ "assignee": "@dev" }))
        .await;
    let number = taken["issues"][0]["number"].clone();
    let updated = f
        .call(
            "IssueUpdate",
            &ctx,
            json!({ "number": number, "assignee": "nobody" }),
        )
        .await;
    assert!(
        updated["assignee"].is_null(),
        "IssueUpdate with \"nobody\" must unassign: {updated}"
    );
}

#[tokio::test]
async fn the_triage_filter_finds_the_cards_nobody_is_on() {
    let f = fixture().await;
    let (project, lead) = f.open("Triage").await;
    let ctx = f.ctx(&project, &lead);
    f.call(
        "ProjectAgentCreate",
        &ctx,
        json!({ "name": "dev", "role": "Codes." }),
    )
    .await;
    for (title, priority) in [("low one", "low"), ("urgent one", "urgent")] {
        f.call(
            "IssueCreate",
            &ctx,
            json!({ "title": title, "priority": priority, "key": title }),
        )
        .await;
    }
    f.call(
        "IssueCreate",
        &ctx,
        json!({ "title": "taken", "assignee": "@dev", "key": "taken" }),
    )
    .await;

    let listed = f
        .call("IssueList", &ctx, json!({ "assignee": "unassigned" }))
        .await;
    assert_eq!(listed["count"], 2);
    let issues = listed["issues"].as_array().expect("issues");
    assert_eq!(issues[0]["title"], "urgent one");
    assert_eq!(issues[1]["title"], "low one");
    let team: Vec<&str> = listed["team"]
        .as_array()
        .expect("team")
        .iter()
        .map(|m| m["handle"].as_str().expect("handle"))
        .collect();
    assert_eq!(team, vec!["@dev", "@lead"]);

    let taken = f
        .call("IssueList", &ctx, json!({ "assignee": "@dev" }))
        .await;
    assert_eq!(taken["count"], 1);
    assert_eq!(taken["issues"][0]["title"], "taken");
}

#[tokio::test]
async fn a_departed_teammate_is_still_named_on_the_timeline_an_agent_reads() {
    let f = fixture().await;
    let (project, lead) = f.open("Turnover").await;
    let ctx = f.ctx(&project, &lead);
    let hired = f
        .call(
            "ProjectAgentCreate",
            &ctx,
            json!({ "name": "test-engineer", "role": "Writes the tests." }),
        )
        .await;
    assert_eq!(hired["handle"], "@test-engineer");
    f.call("IssueCreate", &ctx, json!({ "title": "Cover the parser" }))
        .await;
    f.call(
        "IssueUpdate",
        &ctx,
        json!({ "number": 1, "assignee": "@test-engineer" }),
    )
    .await;

    let leaver = f
        .manager
        .team(&project)
        .await
        .expect("team")
        .into_iter()
        .find(|row| {
            row.team
                .as_ref()
                .is_some_and(|t| t.handle.as_str() == "test-engineer")
        })
        .expect("the hire is on the roster")
        .id;
    f.manager
        .remove_from_team(&project, &leaver)
        .await
        .expect("it leaves the team");
    assert!(
        !f.manager
            .team(&project)
            .await
            .expect("team")
            .iter()
            .any(|row| row.id == leaver),
        "the roster has stopped carrying it, which is the whole problem"
    );

    let card = f.call("IssueGet", &ctx, json!({ "number": 1 })).await;
    let rendered = card.to_string();
    assert!(
        !rendered.contains(leaver.as_str()),
        "no ULID may reach an agent's reader: {rendered}"
    );
    assert_eq!(card["assignee"], "@test-engineer");
    let assigned = card["timeline"]
        .as_array()
        .expect("timeline")
        .iter()
        .filter_map(|entry| entry["event"].as_str())
        .find(|event| event.starts_with("assigned it to"))
        .expect("the assignment is on the timeline");
    assert_eq!(assigned, "assigned it to @test-engineer");
}

#[tokio::test]
async fn a_timeline_never_renders_another_boards_handle() {
    let f = fixture().await;
    let (mine, lead) = f.open("mine").await;
    let (_theirs, their_lead) = f.open("theirs").await;
    let ctx = f.ctx(&mine, &lead);
    f.call("IssueCreate", &ctx, json!({ "title": "our card" }))
        .await;

    f.manager
        .record_event(
            &mine,
            1,
            baybo_store::project::IssueActor::Agent(their_lead.clone()),
            baybo_store::project::IssueEventBody::Comment {
                text: "passing through".to_owned(),
                attachments: Vec::new(),
            },
        )
        .await;

    let card = f.call("IssueGet", &ctx, json!({ "number": 1 })).await;
    let timeline = card["timeline"].as_array().expect("timeline").clone();
    let foreign = timeline
        .iter()
        .find(|entry| entry["event"] == "passing through")
        .expect("the entry is on the card");
    assert_eq!(
        foreign["by"],
        json!(their_lead.as_str()),
        "a foreign id renders as itself, not under this board's naming"
    );
    assert!(
        timeline
            .iter()
            .any(|entry| entry["event"] == "opened the issue" && entry["by"] == json!("@lead")),
        "{timeline:?}"
    );
}

/// A model answering a strict tool schema fills in every field it is
/// offered, and `0` is what it fills an integer with. `parent: 0` used to
/// mean "detach", so a run reporting that it could not start — one
/// `IssueUpdate` carrying a block reason and a full set of filler — quietly
/// took itself out of its parent's plan and zeroed the stage it was planned
/// into. Two cards on the live board lost their parent that way, and the
/// lead spent a run putting the plan back together. The card render carries
/// neither field, so the agent could not have seen it happen either.
#[tokio::test]
async fn a_filler_parent_does_not_take_a_card_out_of_its_plan() {
    let f = fixture().await;
    let (project, lead) = f.open("Planned").await;
    let ctx = f.ctx(&project, &lead);
    f.call(
        "ProjectAgentCreate",
        &ctx,
        json!({ "name": "dev", "role": "Codes." }),
    )
    .await;
    // Distinct `key`s: this fixture's context is a cron fire, so a card
    // opened without one dedupes onto the last.
    f.call(
        "IssueCreate",
        &ctx,
        json!({ "title": "the plan", "key": "plan" }),
    )
    .await;
    f.call(
        "IssueCreate",
        &ctx,
        json!({ "title": "step one", "parent": 1, "stage": 2, "priority": "high", "assignee": "@dev", "key": "step" }),
    )
    .await;
    let plan = f.manager.get_issue(&project, 1).await.expect("plan");
    let placed = f.manager.get_issue(&project, 2).await.expect("step");
    assert_eq!(placed.parent_issue_id.as_ref(), Some(&plan.id));
    assert_eq!(placed.stage, 2);

    f.call(
        "IssueUpdate",
        &ctx,
        json!({
            "number": 2,
            "blocked": "waiting for the plan's first stage",
            "parent": 0,
            "stage": 0,
            "title": "",
            "description": "",
            "clear_description": false,
            "status": "unchanged",
            "priority": "unchanged",
            "assignee": "",
            "cancelled": false,
            "reopen": false,
            "unblock": false,
        }),
    )
    .await;
    let reported = f.manager.get_issue(&project, 2).await.expect("step");
    assert_eq!(
        reported.parent_issue_id.as_ref(),
        Some(&plan.id),
        "the card said it was blocked, not that it had left the plan"
    );
    assert_eq!(
        reported.stage, 2,
        "and half a placement is not a placement: a stage with no parent \
         beside it is filler too"
    );
    assert_eq!(
        reported.blocked_reason.as_deref(),
        Some("waiting for the plan's first stage"),
        "while the field the call was actually about landed"
    );
    assert_eq!(reported.priority, placed.priority);
    assert_eq!(reported.assignee, placed.assignee);

    f.call(
        "IssueUpdate",
        &ctx,
        json!({ "number": 2, "detach_parent": true }),
    )
    .await;
    let detached = f.manager.get_issue(&project, 2).await.expect("step");
    assert_eq!(
        detached.parent_issue_id, None,
        "the explicit intent still detaches"
    );
    assert_eq!(
        detached.stage, 0,
        "and a stage under a parent that is gone is a barrier nobody set"
    );
}

/// Strict-schema providers may materialize an omitted optional integer as
/// zero. A create with that filler is still a top-level card; looking up card
/// #0 made every otherwise-valid `IssueCreate` fail before this normalization.
#[tokio::test]
async fn a_filler_parent_opens_a_top_level_card() {
    let f = fixture().await;
    let (project, lead) = f.open("Root filler").await;
    let ctx = f.ctx(&project, &lead);

    let created = f
        .call(
            "IssueCreate",
            &ctx,
            json!({
                "title": "standalone work",
                "description": "not part of another card",
                "parent": 0,
                "stage": 0,
                "key": "standalone",
            }),
        )
        .await;

    assert_eq!(created["number"], 1, "{created}");
    assert!(created["parent"].is_null(), "{created}");
    let stored = f.manager.get_issue(&project, 1).await.expect("card");
    assert!(stored.parent_issue_id.is_none());

    let schema = f.tool("IssueCreate").parameters_schema();
    assert_eq!(schema["properties"]["parent"]["minimum"], 0);
    assert_eq!(schema["properties"]["priority"]["enum"][0], "none");
}

#[tokio::test]
async fn an_update_that_changes_nothing_is_a_mistake_worth_saying() {
    let f = fixture().await;
    let (project, lead) = f.open("Empty").await;
    let ctx = f.ctx(&project, &lead);
    f.call("IssueCreate", &ctx, json!({ "title": "a card" }))
        .await;

    let err = f.refuse("IssueUpdate", &ctx, json!({ "number": 1 })).await;
    assert!(err.contains("at least one field"), "{err}");
    let same = f
        .call(
            "IssueUpdate",
            &ctx,
            json!({ "number": 1, "status": "backlog" }),
        )
        .await;
    assert_eq!(same["status"], "backlog");
    let timeline = f.call("IssueGet", &ctx, json!({ "number": 1 })).await;
    assert_eq!(
        timeline["timeline"].as_array().expect("timeline").len(),
        1,
        "only the open entry"
    );
}

#[tokio::test]
async fn a_refusal_the_agent_can_fix_comes_back_as_bad_parameters() {
    let f = fixture().await;
    let (project, lead) = f.open("Refusals").await;
    let ctx = f.ctx(&project, &lead);

    for (name, params) in [
        ("IssueCreate", json!({ "title": "  " })),
        (
            "IssueCreate",
            json!({ "title": "unstaffed", "status": "in_progress" }),
        ),
        ("IssueGet", json!({ "number": 99 })),
        ("IssueComment", json!({ "number": 99, "text": "hello" })),
        ("ProjectAgentCreate", json!({ "name": "!!!", "role": "x" })),
    ] {
        let err = f
            .tool(name)
            .execute(params.clone(), &ctx)
            .await
            .expect_err(&format!("{name} {params}"));
        assert!(
            matches!(err, ToolError::InvalidParams(_)),
            "{name} {params}: {err:?}"
        );
    }
}

fn member(name: &str) -> baybo_project::NewTeamMember {
    baybo_project::NewTeamMember {
        name: name.to_owned(),
        role: "does things".to_owned(),
        framework: None,
        llm: baybo_model::LlmPin::unpinned(),
    }
}

mod approvals {
    use super::*;
    use baybo_human_ask::test_support::{MemoryHumanAskStore, NoResume};
    use baybo_human_ask::{
        AskCore, AskQueues, ChannelAskGate, HumanAskManager, HumanAskManagerConfig,
    };
    use baybo_model::human_ask::AskResolution;
    use baybo_model::{ApprovalDecision, IssueTrigger, SessionId, TriggerSource};
    use baybo_store::project::IssueEventBody;
    use baybo_tools::{ApprovalGate, ApprovalRequest};

    /// The board wired to an ask ledger the way boot wires it, plus the owner
    /// channel's gate.
    fn bridge(
        manager: &Arc<ProjectManager>,
        store: &baybo_storage::Store,
    ) -> (Arc<HumanAskManager>, Arc<dyn ApprovalGate>) {
        let core = Arc::new(AskCore::new(MemoryHumanAskStore::new()));
        let queues = AskQueues::new();
        let asks = Arc::new(HumanAskManager::from_config(HumanAskManagerConfig {
            core: Arc::clone(&core),
            queues: queues.clone(),
            resume_sink: Arc::new(NoResume),
        }));
        baybo_project::install_ask_bridge(
            &core,
            manager,
            Arc::clone(&asks),
            Arc::clone(&store.session),
        );
        let gate: Arc<dyn ApprovalGate> = Arc::new(ChannelAskGate::new(
            queues.get_or_create(&baybo_model::ChannelType::owner()),
            core,
        ));
        (asks, gate)
    }

    fn raise(
        gate: &Arc<dyn ApprovalGate>,
        req: ApprovalRequest,
    ) -> tokio::task::JoinHandle<baybo_tools::ApprovalOutcome> {
        let gate = Arc::clone(gate);
        tokio::spawn(async move {
            gate.request(
                req,
                baybo_tools::AskSite::for_test(),
                baybo_tools::AskCancel::never(),
            )
            .await
        })
    }

    async fn wait_until_requested(
        manager: &ProjectManager,
        project: &ProjectId,
        number: i64,
        call_id: &str,
    ) {
        for _ in 0..200 {
            let timeline = manager.timeline(project, number).await.expect("timeline");
            if timeline.iter().any(|e| {
                matches!(&e.body, IssueEventBody::ApprovalRequested { ask_id: c, .. } if c == call_id)
            }) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("the prompt never reached the card");
    }

    fn request(session: &SessionId, call_id: &str) -> ApprovalRequest {
        ApprovalRequest {
            ask_id: call_id.parse().unwrap(),
            tool_call_id: String::new(),
            session_id: session.clone(),
            user_id: "owner".to_owned(),
            tool: "Bash".to_owned(),
            accesses: Vec::new(),
            params_preview: "{\"command\":\"rm -rf build\"}".to_owned(),
            description: Some("Clean the build directory".to_owned()),
        }
    }

    /// An issue session as the router mints one: bound to the agent that
    /// runs it. The binding is what names a prompt on the card, so a fixture
    /// that left it unset would let the gate answer `the operator` and pass.
    async fn issue_session(
        store: &baybo_storage::Store,
        project: &ProjectId,
        number: i64,
        issue_id: IssueId,
        agent: &baybo_model::AgentProfileId,
    ) -> SessionId {
        let now = chrono::Utc::now();
        let id = SessionId::new();
        let session = baybo_model::Session {
            id: id.clone(),
            user: baybo_model::User {
                id: "owner".to_owned(),
                name: None,
                channel: baybo_model::ChannelType::owner(),
            },
            channel: baybo_model::ChannelType::owner(),
            created_at: now,
            last_active: now,
            state: baybo_model::SessionState {
                agent_id: Some(agent.clone()),
                ..baybo_model::SessionState::default()
            },
            root_session_id: id.clone(),
            trigger: TriggerSource::Issue(IssueTrigger {
                project_id: project.clone(),
                issue_id,
                number,
            }),
            lineage: None,
            hidden: false,
            pinned: false,
            archived: false,
            folder_id: None,
            title: None,
        };
        baybo_store::SessionStore::save(store.session.as_ref(), &session)
            .await
            .expect("create session");
        id
    }

    #[tokio::test]
    async fn a_prompt_from_a_run_lands_on_its_card_with_the_answer() {
        let workspace = tempfile::tempdir().expect("tempdir");
        let paths = WorkspacePaths::new(workspace.path().to_path_buf());
        tokio::fs::create_dir_all(paths.work_dir())
            .await
            .expect("work dir");
        let store = baybo_storage::Store::open(workspace.path().join("storage.db"))
            .await
            .expect("store");
        let manager = Arc::new(ProjectManager::new(
            Arc::clone(&store.project),
            Arc::clone(&store.agent_profile),
            Arc::clone(&store.blob),
            paths,
            Arc::new(baybo_project::NoopProjectEvents),
            baybo_project::no_dispatch(),
            baybo_project::no_stopper(),
        ));
        let project = manager
            .create_project(NewProject {
                name: "Approving".to_owned(),
                description: String::new(),
                workdir: None,
                daily_budget: None,
                daily_budget_tokens: None,
                max_parallel_issue_runs: None,
                agents_may_merge: false,
            })
            .await
            .expect("project");
        let lead = manager.team(&project.id).await.expect("team")[0].id.clone();
        let issue = manager
            .create_issue(
                &project.id,
                baybo_store::project::IssueActor::User,
                baybo_project::NewIssueRequest {
                    title: "needs a hand".to_owned(),
                    description: String::new(),
                    attachments: Vec::new(),
                    status: baybo_store::project::IssueStatus::InProgress,
                    priority: baybo_store::project::IssuePriority::None,
                    assignee: Some(lead.clone()),
                    parent: None,
                    stage: 0,
                    source_key: None,
                    filed_from: None,
                },
            )
            .await
            .expect("issue")
            .into_issue();
        let (asks, gate) = bridge(&manager, &store);

        let session =
            issue_session(&store, &project.id, issue.number, issue.id.clone(), &lead).await;
        let parked = raise(&gate, request(&session, "c1"));
        wait_until_requested(&manager, &project.id, issue.number, "c1").await;
        asks.resolve(
            &"c1".parse().expect("ask id"),
            AskResolution::Approval(ApprovalDecision::Deny),
        )
        .await
        .expect("resolve");
        assert_eq!(
            parked.await.expect("request task").decision,
            ApprovalDecision::Deny
        );

        let timeline = manager
            .timeline(&project.id, issue.number)
            .await
            .expect("timeline");
        let requested = timeline
            .iter()
            .find_map(|e| match &e.body {
                IssueEventBody::ApprovalRequested {
                    ask_id,
                    tool,
                    summary,
                    ..
                } => Some((
                    ask_id.clone(),
                    tool.clone(),
                    summary.clone(),
                    e.actor.clone(),
                )),
                _ => None,
            })
            .expect("the prompt is on the card");
        assert_eq!(requested.0, "c1");
        assert_eq!(requested.1, "Bash");
        assert_eq!(requested.2, "Clean the build directory");
        assert_eq!(
            requested.3,
            baybo_store::project::IssueActor::Agent(lead),
            "a prompt is something the agent asked for, not something the operator did"
        );
        assert!(timeline.iter().any(|e| matches!(
            &e.body,
            IssueEventBody::ApprovalResolved { ask_id, decision, resolution }
                if ask_id == "c1"
                    && *decision == ApprovalDecision::Deny
                    && *resolution == baybo_model::ApprovalResolution::Answered
        )));
    }

    #[tokio::test]
    async fn a_dropped_prompt_stays_open_until_a_verb_abandons_it() {
        let workspace = tempfile::tempdir().expect("tempdir");
        let paths = WorkspacePaths::new(workspace.path().to_path_buf());
        tokio::fs::create_dir_all(paths.work_dir())
            .await
            .expect("work dir");
        let store = baybo_storage::Store::open(workspace.path().join("storage.db"))
            .await
            .expect("store");
        let manager = Arc::new(ProjectManager::new(
            Arc::clone(&store.project),
            Arc::clone(&store.agent_profile),
            Arc::clone(&store.blob),
            paths,
            Arc::new(baybo_project::NoopProjectEvents),
            baybo_project::no_dispatch(),
            baybo_project::no_stopper(),
        ));
        let project = manager
            .create_project(NewProject {
                name: "Abandoning".to_owned(),
                description: String::new(),
                workdir: None,
                daily_budget: None,
                daily_budget_tokens: None,
                max_parallel_issue_runs: None,
                agents_may_merge: false,
            })
            .await
            .expect("project");
        let lead = manager.team(&project.id).await.expect("team")[0].id.clone();
        let issue = manager
            .create_issue(
                &project.id,
                baybo_store::project::IssueActor::User,
                baybo_project::NewIssueRequest {
                    title: "left waiting".to_owned(),
                    description: String::new(),
                    attachments: Vec::new(),
                    status: baybo_store::project::IssueStatus::InProgress,
                    priority: baybo_store::project::IssuePriority::None,
                    assignee: Some(lead.clone()),
                    parent: None,
                    stage: 0,
                    source_key: None,
                    filed_from: None,
                },
            )
            .await
            .expect("issue")
            .into_issue();
        let (asks, gate) = bridge(&manager, &store);

        let session =
            issue_session(&store, &project.id, issue.number, issue.id.clone(), &lead).await;
        let parked = raise(&gate, request(&session, "c7"));
        wait_until_requested(&manager, &project.id, issue.number, "c7").await;

        // The process goes down with the prompt still up: the request future
        // is dropped undecided, and the ask survives for the next process.
        parked.abort();
        let _ = parked.await;
        let resolved = |timeline: &[baybo_store::project::IssueEventRow]| {
            timeline.iter().any(|e| {
                matches!(
                    &e.body,
                    IssueEventBody::ApprovalResolved { ask_id, decision, resolution }
                        if ask_id == "c7"
                            && *decision == ApprovalDecision::Deny
                            && *resolution == baybo_model::ApprovalResolution::Abandoned
                )
            })
        };
        let timeline = manager
            .timeline(&project.id, issue.number)
            .await
            .expect("timeline");
        assert!(!resolved(&timeline), "a dropped waiter is not an answer");

        assert_eq!(
            asks.abandon_for_session(&session).await.expect("abandon"),
            1
        );
        let timeline = manager
            .timeline(&project.id, issue.number)
            .await
            .expect("timeline");
        assert!(resolved(&timeline), "the abandon closes the card's entry");
    }

    #[tokio::test]
    async fn a_prompt_from_an_ordinary_session_stays_off_every_card() {
        let workspace = tempfile::tempdir().expect("tempdir");
        let paths = WorkspacePaths::new(workspace.path().to_path_buf());
        tokio::fs::create_dir_all(paths.work_dir())
            .await
            .expect("work dir");
        let store = baybo_storage::Store::open(workspace.path().join("storage.db"))
            .await
            .expect("store");
        let manager = Arc::new(ProjectManager::new(
            Arc::clone(&store.project),
            Arc::clone(&store.agent_profile),
            Arc::clone(&store.blob),
            paths,
            Arc::new(baybo_project::NoopProjectEvents),
            baybo_project::no_dispatch(),
            baybo_project::no_stopper(),
        ));
        let project = manager
            .create_project(NewProject {
                name: "Ordinary".to_owned(),
                description: String::new(),
                workdir: None,
                daily_budget: None,
                daily_budget_tokens: None,
                max_parallel_issue_runs: None,
                agents_may_merge: false,
            })
            .await
            .expect("project");
        let lead = manager.team(&project.id).await.expect("team")[0].id.clone();
        let issue = manager
            .create_issue(
                &project.id,
                baybo_store::project::IssueActor::User,
                baybo_project::NewIssueRequest {
                    title: "untouched".to_owned(),
                    description: String::new(),
                    attachments: Vec::new(),
                    status: baybo_store::project::IssueStatus::InProgress,
                    priority: baybo_store::project::IssuePriority::None,
                    assignee: Some(lead.clone()),
                    parent: None,
                    stage: 0,
                    source_key: None,
                    filed_from: None,
                },
            )
            .await
            .expect("issue")
            .into_issue();
        let (asks, gate) = bridge(&manager, &store);

        let session = SessionId::from("not-an-issue".to_owned());
        let parked = raise(&gate, request(&session, "c9"));
        while !asks.has_live_pending_ask(&session) {
            tokio::task::yield_now().await;
        }
        asks.resolve(
            &"c9".parse().expect("ask id"),
            AskResolution::Approval(ApprovalDecision::Approve),
        )
        .await
        .expect("resolve");
        assert_eq!(
            parked.await.expect("request task").decision,
            ApprovalDecision::Approve
        );
        let timeline = manager
            .timeline(&project.id, issue.number)
            .await
            .expect("timeline");
        assert!(!timeline.iter().any(|e| matches!(
            &e.body,
            IssueEventBody::ApprovalRequested { .. } | IssueEventBody::ApprovalResolved { .. }
        )));
    }
}

#[tokio::test]
async fn the_triage_read_says_who_is_free_and_what_is_stuck() {
    let f = fixture().await;
    let (project, lead) = f.open("Triage Facts").await;
    let ctx = f.ctx(&project, &lead);
    f.call(
        "ProjectAgentCreate",
        &ctx,
        json!({ "name": "dev", "role": "Codes." }),
    )
    .await;

    f.call(
        "IssueCreate",
        &ctx,
        json!({ "title": "in flight", "assignee": "@dev", "status": "in_progress", "key": "in-flight" }),
    )
    .await;
    f.call(
        "IssueCreate",
        &ctx,
        json!({ "title": "waiting", "key": "waiting" }),
    )
    .await;

    let listed = f
        .call("IssueList", &ctx, json!({ "assignee": "unassigned" }))
        .await;
    assert_eq!(listed["count"], 1, "the filter still narrows the rows");

    let team = listed["team"].as_array().expect("team");
    let dev = team
        .iter()
        .find(|m| m["handle"] == "@dev")
        .expect("dev is on the roster");
    assert_eq!(
        dev["working_on"].as_array().expect("working_on"),
        &vec![json!(1)],
        "load is derived from runs over the whole board, not from the filtered rows"
    );
    let lead_row = team
        .iter()
        .find(|m| m["handle"] == "@lead")
        .expect("the lead is on the roster");
    assert_eq!(lead_row["lead"], true);
    assert_eq!(
        lead_row["you"], true,
        "the caller needs its own handle to assign work to itself"
    );
    assert!(lead_row.get("working_on").is_none(), "nothing in flight");
}

#[tokio::test]
async fn an_exhausted_board_reads_as_idle_and_says_why() {
    let f = fixture().await;
    let project = f
        .manager
        .create_project(NewProject {
            name: "Skint".to_owned(),
            description: String::new(),
            workdir: None,
            daily_budget: Some(baybo_model::MicroUsd::ZERO),
            daily_budget_tokens: None,
            max_parallel_issue_runs: None,
            agents_may_merge: false,
        })
        .await
        .expect("project");
    let lead = f.manager.team(&project.id).await.expect("team")[0]
        .id
        .clone();
    let ctx = f.ctx(&project.id, &lead);
    f.call(
        "IssueCreate",
        &ctx,
        json!({ "title": "held work", "assignee": "@lead", "status": "in_progress" }),
    )
    .await;

    let listed = f.call("IssueList", &ctx, json!({})).await;
    let lead_row = listed["team"]
        .as_array()
        .expect("team")
        .iter()
        .find(|m| m["handle"] == "@lead")
        .expect("lead");
    assert!(
        lead_row.get("working_on").is_none(),
        "a held run is not somebody working: {lead_row}"
    );
    assert_eq!(
        listed["board"]["held"].as_array().expect("held"),
        &vec![json!(1)]
    );
    assert_eq!(listed["board"]["budget"]["exhausted"], true);
    assert_eq!(listed["board"]["budget"]["limit"], "$0.00");
}

#[tokio::test]
async fn a_board_held_on_tokens_reports_tokens_not_dollars() {
    let f = fixture().await;
    let project = f
        .manager
        .create_project(NewProject {
            name: "Token plan".to_owned(),
            description: String::new(),
            workdir: None,
            daily_budget: None,
            daily_budget_tokens: Some(0),
            max_parallel_issue_runs: None,
            agents_may_merge: false,
        })
        .await
        .expect("project");
    let lead = f.manager.team(&project.id).await.expect("team")[0]
        .id
        .clone();
    let ctx = f.ctx(&project.id, &lead);
    f.call(
        "IssueCreate",
        &ctx,
        json!({ "title": "held work", "assignee": "@lead", "status": "in_progress" }),
    )
    .await;

    let listed = f.call("IssueList", &ctx, json!({})).await;
    let budget = &listed["board"]["budget"];
    assert_eq!(budget["exhausted"], true);
    assert_eq!(budget["limit"], "0 tokens");
    assert_eq!(budget["spent"], "0 tokens");
    assert!(
        !budget.to_string().contains('$'),
        "a board with no money ceiling must not be described in money: {budget}"
    );
}

#[tokio::test]
async fn a_board_with_no_ceiling_reports_no_budget() {
    let f = fixture().await;
    let (project, lead) = f.open("Unlimited").await;
    let ctx = f.ctx(&project, &lead);
    let listed = f.call("IssueList", &ctx, json!({})).await;
    assert!(
        listed["board"].get("budget").is_none(),
        "{}",
        listed["board"]
    );
    assert!(listed["board"].get("held").is_none());
}

#[tokio::test]
async fn a_parent_row_carries_its_progress_and_open_stages() {
    let f = fixture().await;
    let (project, lead) = f.open("Stages").await;
    let ctx = f.ctx(&project, &lead);
    f.call(
        "IssueCreate",
        &ctx,
        json!({ "title": "the whole thing", "key": "parent" }),
    )
    .await;
    for (title, stage) in [("design", 0), ("build", 1)] {
        f.call(
            "IssueCreate",
            &ctx,
            json!({ "title": title, "parent": 1, "stage": stage, "key": title }),
        )
        .await;
    }
    f.call(
        "IssueUpdate",
        &ctx,
        json!({ "number": 2, "status": "done" }),
    )
    .await;

    let listed = f
        .call("IssueList", &ctx, json!({ "status": "backlog" }))
        .await;
    let parent = listed["issues"]
        .as_array()
        .expect("issues")
        .iter()
        .find(|i| i["number"] == 1)
        .expect("the parent");
    assert_eq!(parent["sub_issues"]["done"], 1);
    assert_eq!(parent["sub_issues"]["total"], 2);
    assert_eq!(
        parent["sub_issues"]["open_stages"]
            .as_array()
            .expect("stages"),
        &vec![json!(1)],
        "stage 0 finished, so stage 1 is what is left"
    );
    assert!(parent.get("parent").is_none(), "a top-level card has none");

    let child = listed["issues"]
        .as_array()
        .expect("issues")
        .iter()
        .find(|i| i["number"] == 3)
        .expect("the step still in backlog");
    assert_eq!(child["parent"], 1);
    assert_eq!(child["stage"], 1);
}

fn numbers(listed: &Value) -> Vec<i64> {
    listed["issues"]
        .as_array()
        .expect("issues")
        .iter()
        .map(|issue| issue["number"].as_i64().expect("number"))
        .collect()
}

/// Files `count` cards on a fresh board and finishes every one of them.
/// A distinct `key` per card because the context is a cron fire, where a
/// card filed without one dedupes onto the last.
async fn done_board(f: &Fixture, name: &str, count: i64) -> (ProjectId, ToolContext) {
    let (project, lead) = f.open(name).await;
    let ctx = f.ctx(&project, &lead);
    for n in 1..=count {
        f.call(
            "IssueCreate",
            &ctx,
            json!({ "title": format!("card {n}"), "key": format!("c{n}") }),
        )
        .await;
        f.call(
            "IssueUpdate",
            &ctx,
            json!({ "number": n, "status": "done" }),
        )
        .await;
    }
    (project, ctx)
}

/// Done is the one column that only grows — nothing purges an issue row —
/// so a read caps it. A capped read must not read as a short board: what
/// it held back and where to continue are both on the response.
#[tokio::test]
async fn a_read_caps_the_done_column_and_says_what_it_left_out() {
    let f = fixture().await;
    let (_project, ctx) = done_board(&f, "History", 18).await;

    let listed = f.call("IssueList", &ctx, json!({})).await;
    assert_eq!(listed["count"], 15, "{listed}");
    assert_eq!(listed["done_omitted"], 3);
    assert_eq!(
        listed["done_continue_before"], 4,
        "the oldest card this read returned"
    );
    assert!(
        numbers(&listed).iter().all(|n| *n >= 4),
        "a read keeps the newest cards: {:?}",
        numbers(&listed)
    );
}

/// The cursor is what makes the cap honest rather than lossy: every card
/// it held back is reachable, exactly once.
#[tokio::test]
async fn paging_back_through_done_reaches_every_card_the_cap_held_back() {
    let f = fixture().await;
    let (_project, ctx) = done_board(&f, "History", 20).await;

    let mut before: Option<i64> = None;
    let mut seen: Vec<i64> = Vec::new();
    let mut pages = 0;
    for _ in 0..5 {
        let params = match before {
            Some(n) => json!({ "status": "done", "before": n }),
            None => json!({ "status": "done" }),
        };
        let page = f.call("IssueList", &ctx, params).await;
        pages += 1;
        seen.extend(numbers(&page));
        before = page.get("done_continue_before").and_then(Value::as_i64);
        if before.is_none() {
            break;
        }
    }

    assert!(before.is_none(), "the walk back never ended");
    assert_eq!(pages, 2, "20 cards past a cap of 15 is two reads, not one");
    seen.sort_unstable();
    assert_eq!(
        seen,
        (1..=20).collect::<Vec<i64>>(),
        "every card once, no gap and no repeat"
    );
}

/// `before` has no "unset" spelling an integer parameter can carry, so a
/// caller reaches for `0` — and card numbers being 1-based, that bound
/// answered "no such card" for the whole board. It is read as no bound,
/// the way an empty `query` and an empty `assignee` already are, because a
/// filter that silently empties the board is indistinguishable from an
/// empty board.
#[tokio::test]
async fn a_bound_below_the_first_card_is_no_bound() {
    let f = fixture().await;
    let (project, lead) = f.open("Bound").await;
    let ctx = f.ctx(&project, &lead);
    for n in 1..=3 {
        f.call(
            "IssueCreate",
            &ctx,
            json!({ "title": format!("card {n}"), "key": format!("c{n}") }),
        )
        .await;
    }

    let unbounded = f.call("IssueList", &ctx, json!({})).await;
    assert_eq!(unbounded["count"], 3, "{unbounded}");

    for bound in [0, -1] {
        let listed = f.call("IssueList", &ctx, json!({ "before": bound })).await;
        assert_eq!(
            listed["count"], 3,
            "before {bound} excluded the board: {listed}"
        );
    }

    let bounded = f.call("IssueList", &ctx, json!({ "before": 2 })).await;
    assert_eq!(bounded["count"], 1, "a real bound still bounds: {bounded}");
    assert_eq!(bounded["issues"][0]["number"], 1);
    assert_eq!(
        f.tool("IssueList").parameters_schema()["properties"]["before"]["minimum"],
        0
    );
}

/// The cap is Done's alone. A live column is a working set somebody keeps
/// small, and triage reading a silently partial board is worse than a long
/// one.
#[tokio::test]
async fn the_live_columns_are_never_capped() {
    let f = fixture().await;
    let (project, lead) = f.open("Backlog").await;
    let ctx = f.ctx(&project, &lead);
    for n in 1..=18 {
        f.call(
            "IssueCreate",
            &ctx,
            json!({ "title": format!("card {n}"), "key": format!("c{n}") }),
        )
        .await;
    }

    let listed = f.call("IssueList", &ctx, json!({})).await;
    assert_eq!(listed["count"], 18, "{listed}");
    assert!(
        listed.get("done_omitted").is_none(),
        "nothing was held back: {listed}"
    );
}

/// A card is written up in its description, which the row deliberately
/// never carries — so a search reading only titles would miss most of what
/// it is asked to find.
#[tokio::test]
async fn a_search_matches_the_description_it_does_not_return() {
    let f = fixture().await;
    let (project, lead) = f.open("Search").await;
    let ctx = f.ctx(&project, &lead);
    f.call(
        "IssueCreate",
        &ctx,
        json!({
            "title": "parser follow-up",
            "description": "doc comments split by a blank line are dropped by LexedStr",
            "key": "a",
        }),
    )
    .await;
    f.call(
        "IssueCreate",
        &ctx,
        json!({ "title": "unrelated", "key": "b" }),
    )
    .await;

    let hit = f
        .call("IssueList", &ctx, json!({ "query": "LEXEDSTR" }))
        .await;
    assert_eq!(hit["count"], 1, "case does not matter: {hit}");
    assert_eq!(hit["issues"][0]["number"], 1);
    assert!(
        hit["issues"][0].get("description").is_none(),
        "the description is matched, never returned"
    );

    let all = f.call("IssueList", &ctx, json!({ "query": "  " })).await;
    assert_eq!(all["count"], 2, "an empty query is no question");
}

/// A search is a question about existence, so it reaches both places a
/// plain read hides a card: past the Done cap, and among the cancelled.
/// Answering "nothing" is how the same card gets filed twice.
#[tokio::test]
async fn a_search_reaches_past_the_cap_and_into_cancelled_cards() {
    let f = fixture().await;
    let (project, lead) = f.open("Search").await;
    let ctx = f.ctx(&project, &lead);
    f.call(
        "IssueCreate",
        &ctx,
        json!({ "title": "the salsa rework", "key": "old" }),
    )
    .await;
    f.call(
        "IssueUpdate",
        &ctx,
        json!({ "number": 1, "status": "done" }),
    )
    .await;
    f.call(
        "IssueCreate",
        &ctx,
        json!({ "title": "the salsa spike", "key": "gone" }),
    )
    .await;
    f.call(
        "IssueUpdate",
        &ctx,
        json!({ "number": 2, "cancelled": true }),
    )
    .await;
    for n in 3..=20 {
        f.call(
            "IssueCreate",
            &ctx,
            json!({ "title": format!("card {n}"), "key": format!("c{n}") }),
        )
        .await;
        f.call(
            "IssueUpdate",
            &ctx,
            json!({ "number": n, "status": "done" }),
        )
        .await;
    }

    let plain = f.call("IssueList", &ctx, json!({})).await;
    assert!(
        !numbers(&plain).contains(&1),
        "the cap holds the oldest finished card back: {:?}",
        numbers(&plain)
    );
    assert!(
        !numbers(&plain).contains(&2),
        "a cancelled card is not live work"
    );

    let found = f.call("IssueList", &ctx, json!({ "query": "salsa" })).await;
    let mut hits = numbers(&found);
    hits.sort_unstable();
    assert_eq!(hits, vec![1, 2], "both, though a plain read shows neither");
    let cancelled = found["issues"]
        .as_array()
        .expect("issues")
        .iter()
        .find(|issue| issue["number"] == 2)
        .expect("the cancelled card");
    assert_eq!(
        cancelled["cancelled"], true,
        "a search hides nothing, so the row has to say what it is"
    );
}

mod dedupe {
    use super::*;
    use baybo_model::{CronTrigger, TriggerSource};

    fn fire_ctx(
        f: &Fixture,
        project: &ProjectId,
        agent: &baybo_model::AgentProfileId,
        job: &str,
    ) -> ToolContext {
        ToolContext {
            session_trigger: TriggerSource::Cron(CronTrigger {
                cron_job_id: job.to_owned(),
                origin_session_id: None,
                conversation: true,
                job_title: Some("nightly check".to_owned()),
                project_id: Some(project.clone()),
            }),
            agent_id: agent.clone(),
            workspace_paths: f.paths.clone(),
            ..ToolContext::for_test()
        }
    }

    #[tokio::test]
    async fn a_daily_check_keeps_one_open_card_without_being_asked() {
        let f = fixture().await;
        let (project, lead) = f.open("Nightly").await;
        let ctx = fire_ctx(&f, &project, &lead, "cj-1");

        let first = f
            .call("IssueCreate", &ctx, json!({ "title": "the build is red" }))
            .await;
        assert_eq!(first["number"], 1);
        assert!(first.get("already_open").is_none());

        let second = f
            .call("IssueCreate", &ctx, json!({ "title": "the build is red" }))
            .await;
        assert_eq!(second["number"], 1, "the same card, not a second one");
        assert_eq!(second["already_open"], true);
        assert_eq!(
            f.manager.list_issues(&project).await.expect("issues").len(),
            1
        );
    }

    #[tokio::test]
    async fn a_finished_card_releases_its_key_for_the_next_occurrence() {
        let f = fixture().await;
        let (project, lead) = f.open("Recurring").await;
        let ctx = fire_ctx(&f, &project, &lead, "cj-1");
        f.call(
            "IssueCreate",
            &ctx,
            json!({ "title": "this month's failure" }),
        )
        .await;
        f.call(
            "IssueUpdate",
            &ctx,
            json!({ "number": 1, "status": "done" }),
        )
        .await;

        let next = f
            .call(
                "IssueCreate",
                &ctx,
                json!({ "title": "next month's failure" }),
            )
            .await;
        assert_eq!(next["number"], 2);
        assert!(next.get("already_open").is_none());

        f.call(
            "IssueUpdate",
            &ctx,
            json!({ "number": 2, "cancelled": true }),
        )
        .await;
        let third = f
            .call("IssueCreate", &ctx, json!({ "title": "and again" }))
            .await;
        assert_eq!(third["number"], 3);
    }

    #[tokio::test]
    async fn a_suffix_lets_one_check_file_several_cards() {
        let f = fixture().await;
        let (project, lead) = f.open("Several").await;
        let ctx = fire_ctx(&f, &project, &lead, "cj-1");
        for suffix in ["parser", "lexer"] {
            f.call(
                "IssueCreate",
                &ctx,
                json!({ "title": format!("{suffix} is failing"), "key": suffix }),
            )
            .await;
        }
        assert_eq!(
            f.manager.list_issues(&project).await.expect("issues").len(),
            2
        );
        let again = f
            .call(
                "IssueCreate",
                &ctx,
                json!({ "title": "parser is failing", "key": "parser" }),
            )
            .await;
        assert_eq!(again["already_open"], true);
    }

    #[tokio::test]
    async fn two_jobs_on_one_board_do_not_collide() {
        let f = fixture().await;
        let (project, lead) = f.open("Two Jobs").await;
        f.call(
            "IssueCreate",
            &fire_ctx(&f, &project, &lead, "cj-1"),
            json!({ "title": "from job one" }),
        )
        .await;
        let second = f
            .call(
                "IssueCreate",
                &fire_ctx(&f, &project, &lead, "cj-2"),
                json!({ "title": "from job two" }),
            )
            .await;
        assert_eq!(second["number"], 2);
        assert!(second.get("already_open").is_none());
    }

    #[tokio::test]
    async fn an_issue_run_gets_no_key_and_so_never_dedupes() {
        let f = fixture().await;
        let (project, lead) = f.open("Runs").await;
        let origin = f
            .manager
            .create_issue(
                &project,
                baybo_store::project::IssueActor::User,
                baybo_project::NewIssueRequest {
                    title: "origin".to_owned(),
                    description: String::new(),
                    attachments: Vec::new(),
                    status: baybo_store::project::IssueStatus::Backlog,
                    priority: baybo_store::project::IssuePriority::None,
                    assignee: None,
                    parent: None,
                    stage: 0,
                    source_key: None,
                    filed_from: None,
                },
            )
            .await
            .expect("origin")
            .into_issue();
        let ctx = f.ctx_on(&project, &lead, &origin);
        for _ in 0..2 {
            f.call("IssueCreate", &ctx, json!({ "title": "same title" }))
                .await;
        }
        assert_eq!(
            f.manager.list_issues(&project).await.expect("issues").len(),
            3
        );
    }
}

#[tokio::test]
async fn a_card_a_run_files_carries_the_card_that_run_was_on() {
    let f = fixture().await;
    let (project, lead) = f.open("rglide").await;
    let origin = f
        .manager
        .create_issue(
            &project,
            baybo_store::project::IssueActor::User,
            baybo_project::NewIssueRequest {
                title: "HIR lowering".to_owned(),
                description: String::new(),
                attachments: Vec::new(),
                status: baybo_store::project::IssueStatus::Backlog,
                priority: baybo_store::project::IssuePriority::None,
                assignee: None,
                parent: None,
                stage: 0,
                source_key: None,
                filed_from: None,
            },
        )
        .await
        .expect("origin")
        .into_issue();

    assert!(
        !f.tool("IssueCreate").parameters_schema()["properties"]
            .as_object()
            .expect("properties")
            .keys()
            .any(|k| k.contains("from")),
        "the model is never asked where a card came from — the session already knows, and a \
         parameter it can forget, mistype, or confuse with `parent` is a worse answer than no \
         parameter"
    );

    let filed = f
        .call(
            "IssueCreate",
            &f.ctx_on(&project, &lead, &origin),
            json!({ "title": "a parse bug the review turned up" }),
        )
        .await;
    let filed = f
        .manager
        .get_issue(&project, filed["number"].as_i64().expect("number"))
        .await
        .expect("filed");
    assert_eq!(
        filed.filed_from,
        Some(origin.id.clone()),
        "a card opened from inside #1's run came out of #1"
    );
    assert!(
        f.manager
            .timeline(&project, origin.number)
            .await
            .expect("origin timeline")
            .iter()
            .any(|e| matches!(
                &e.body,
                baybo_store::project::IssueEventBody::Filed { number } if *number == filed.number
            )),
        "and #1 says so, which is the direction nothing else answered"
    );

    let scheduled = f
        .call(
            "IssueCreate",
            &f.ctx(&project, &lead),
            json!({ "title": "LSP alignment with gopls" }),
        )
        .await;
    assert_eq!(
        f.manager
            .get_issue(&project, scheduled["number"].as_i64().expect("number"))
            .await
            .expect("scheduled")
            .filed_from,
        None,
        "a card opened by a project cron came out of no card, so it is a root"
    );
}
