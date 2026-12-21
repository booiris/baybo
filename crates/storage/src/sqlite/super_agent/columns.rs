use baybo_model::event_log::EventScope;
use baybo_model::{AttemptId, IssueRunId, SessionId, TurnId};
use baybo_store::work::{
    AgentGrant, Attempt, Deliverable, Failure, Grant, Question, WorkAccess, WorkRow, WorkSpec,
    WorkState,
};
use rusqlite::{Row, Transaction, named_params};
use serde::de::{DeserializeOwned, value::StrDeserializer};

use crate::sqlite::row::RowDecoder;
use crate::sqlite::time::{from_parts, from_us, subus_ns, to_us};

pub(super) const WORK: RowDecoder<WorkRow> = RowDecoder {
    table: "work_items",
    key: "work_id",
    decode: |row| {
        let consumed_seq = row.get::<_, i64>("consumed_seq")?.try_into()?;
        let spec = WorkSpec {
            goal: row.get_ref("goal_event_id")?.as_str()?.parse()?,
            required: tag(row, "required")?,
            home: SessionId::from(row.get_ref("home_session_id")?.as_str()?),
            notify: row.get("notify")?,
            attempt_limit: row.get("attempt_limit")?,
            calls_per_attempt: row.get::<_, u32>("calls_per_attempt")?.try_into()?,
            retry_limit: row.get("retry_limit")?,
            grant: Grant {
                agent: match row.get::<_, Option<String>>("owner")? {
                    None => None,
                    Some(owner) => Some(AgentGrant {
                        owner,
                        profile: baybo_model::AgentProfileId::parse(
                            row.get::<_, String>("profile")?,
                        )?,
                        channel: baybo_model::ChannelType::from(row.get::<_, String>("channel")?),
                        workspace: row.get::<_, String>("workspace")?.into(),
                        basis: row.get("basis")?,
                        access: tag(row, "access")?,
                    }),
                },
                revision: row.get_ref("grant_revision")?.as_str()?.parse()?,
                expires_at: from_parts(
                    row.get("grant_expires_at")?,
                    row.get("grant_expires_subus_ns")?,
                )?,
                project_run: row
                    .get::<_, Option<String>>("grant_project_run")?
                    .map(IssueRunId::from),
                private_draft: row.get("grant_private_draft")?,
            },
        };
        Ok(WorkRow {
            scope: EventScope(row.get("scope")?),
            id: row.get_ref("work_id")?.as_str()?.parse()?,
            version: row.get::<_, i64>("version")?.try_into()?,
            input_seq: row.get::<_, i64>("input_seq")?.try_into()?,
            consumed_seq,
            spec,
            session_id: SessionId::from(row.get_ref("session_id")?.as_str()?),
            remaining: row.get("remaining")?,
            retries: row.get("retries")?,
            effect_turn: row
                .get::<_, Option<String>>("effect_turn")?
                .map(|id| id.parse())
                .transpose()?,
            state: read_state(row, consumed_seq)?,
        })
    },
};

fn tag<T: DeserializeOwned>(row: &Row<'_>, name: &str) -> anyhow::Result<T> {
    let text = row.get_ref(name)?.as_str()?;
    Ok(T::deserialize(
        StrDeserializer::<serde::de::value::Error>::new(text),
    )?)
}

fn read_state(row: &Row<'_>, consumed_seq: u64) -> anyhow::Result<WorkState> {
    let active = || -> anyhow::Result<Attempt> {
        Ok(Attempt {
            attempt_id: row.get_ref("attempt_id")?.as_str()?.parse()?,
            turn_id: row.get_ref("turn_id")?.as_str()?.parse()?,
            after_seq: consumed_seq,
            through_seq: row.get::<_, i64>("through_seq")?.try_into()?,
        })
    };
    Ok(match row.get_ref("state")?.as_str()? {
        "Queued" => WorkState::Queued {
            retry_at: from_us(row.get("retry_at")?)
                .ok_or_else(|| anyhow::anyhow!("invalid retry time"))?,
        },
        "Running" => WorkState::Running { active: active()? },
        "Stopping" => WorkState::Stopping { active: active()? },
        "WaitingEvent" => WorkState::WaitingEvent {
            run_id: IssueRunId::from(row.get_ref("wait_run_id")?.as_str()?),
        },
        "WaitingUser" => WorkState::WaitingUser {
            question_id: row.get_ref("question_id")?.as_str()?.parse()?,
            question: tag(row, "question")?,
        },
        "Done" => WorkState::Done {
            result: row.get_ref("result_turn_id")?.as_str()?.parse()?,
        },
        "Failed" => WorkState::Failed {
            reason: tag(row, "failure_reason")?,
        },
        "Cancelled" => WorkState::Cancelled,
        _ => anyhow::bail!("unknown work state"),
    })
}

#[derive(Default)]
struct StateColumns<'a> {
    kind: &'static str,
    retry_at: Option<i64>,
    active: Option<Attempt>,
    wait_run: Option<&'a str>,
    question_id: Option<AttemptId>,
    question: Option<&'static str>,
    result: Option<TurnId>,
    failure: Option<&'static str>,
}

impl<'a> From<&'a WorkState> for StateColumns<'a> {
    fn from(state: &'a WorkState) -> Self {
        let mut fields = Self::default();
        fields.kind = match state {
            WorkState::Queued { retry_at } => {
                fields.retry_at = Some(to_us(*retry_at));
                "Queued"
            }
            WorkState::Running { active } => {
                fields.active = Some(*active);
                "Running"
            }
            WorkState::Stopping { active } => {
                fields.active = Some(*active);
                "Stopping"
            }
            WorkState::WaitingEvent { run_id } => {
                fields.wait_run = Some(run_id.as_str());
                "WaitingEvent"
            }
            WorkState::WaitingUser {
                question_id,
                question,
            } => {
                fields.question_id = Some(*question_id);
                fields.question = Some(match question {
                    Question::Material => "Material",
                    Question::Clarification => "Clarification",
                    Question::VerifyEffects => "VerifyEffects",
                });
                "WaitingUser"
            }
            WorkState::Done { result } => {
                fields.result = Some(*result);
                "Done"
            }
            WorkState::Failed { reason } => {
                fields.failure = Some(match reason {
                    Failure::InvalidReport => "InvalidReport",
                    Failure::Permission => "Permission",
                    Failure::Budget => "Budget",
                    Failure::Blocked => "Blocked",
                    Failure::RetryLimit => "RetryLimit",
                });
                "Failed"
            }
            WorkState::Cancelled => "Cancelled",
        };
        fields
    }
}

pub(super) fn insert(tx: &Transaction<'_>, row: &WorkRow) -> anyhow::Result<usize> {
    let spec = &row.spec;
    let grant = &spec.grant;
    let state = StateColumns::from(&row.state);
    if let Some(active) = state.active {
        anyhow::ensure!(
            active.after_seq == row.consumed_seq,
            "invalid work claim lower bound"
        );
    }
    let required = match spec.required {
        Deliverable::Summary => "Summary",
        Deliverable::PrivateDraft => "PrivateDraft",
    };
    let changed = tx.execute(
        r#"INSERT INTO work_items (
            scope,work_id,version,input_seq,consumed_seq,goal_event_id,required,home_session_id,
            session_id,notify,grant_revision,grant_expires_at,grant_expires_subus_ns,
            grant_project_run,grant_private_draft,attempt_limit,calls_per_attempt,retry_limit,
            remaining,retries,state,retry_at,attempt_id,turn_id,through_seq,wait_run_id,
            question_id,question,result_turn_id,failure_reason
        ) VALUES (
            :scope,:id,:version,:input,:consumed,:goal,:required,:home,
            :session,:notify,:revision,:expires,:ns,:run,:draft,:attempts,:calls,:retry_limit,
            :remaining,:retries,:state,:retry_at,:attempt,:turn,:through,:wait_run,
            :question_id,:question,:result,:failure
        ) ON CONFLICT(scope,work_id) DO NOTHING"#,
        named_params! {
            ":scope": row.scope.0,
            ":id": row.id.to_string(),
            ":version": i64::try_from(row.version)?,
            ":input": i64::try_from(row.input_seq)?,
            ":consumed": i64::try_from(row.consumed_seq)?,
            ":goal": spec.goal.to_string(),
            ":required": required,
            ":home": spec.home.as_str(),
            ":session": row.session_id.as_str(),
            ":notify": spec.notify,
            ":revision": grant.revision.to_string(),
            ":expires": to_us(grant.expires_at),
            ":ns": subus_ns(grant.expires_at),
            ":run": grant.project_run.as_ref().map(IssueRunId::as_str),
            ":draft": grant.private_draft,
            ":attempts": spec.attempt_limit,
            ":calls": spec.calls_per_attempt.get(),
            ":retry_limit": spec.retry_limit,
            ":remaining": row.remaining,
            ":retries": row.retries,
            ":state": state.kind,
            ":retry_at": state.retry_at,
            ":attempt": state.active.map(|a| a.attempt_id.to_string()),
            ":turn": state.active.map(|a| a.turn_id.to_string()),
            ":through": state.active.map(|a| i64::try_from(a.through_seq)).transpose()?,
            ":wait_run": state.wait_run,
            ":question_id": state.question_id.map(|id| id.to_string()),
            ":question": state.question,
            ":result": state.result.map(|id| id.to_string()),
            ":failure": state.failure,
        },
    )?;
    if changed == 1
        && let Some(agent) = &grant.agent
    {
        let access = match agent.access {
            WorkAccess::Inherit => "Inherit",
            WorkAccess::ReadOnly => "ReadOnly",
            WorkAccess::MaterialsOnly => "MaterialsOnly",
            WorkAccess::Deny => "Deny",
        };
        tx.execute(
            "INSERT INTO work_agent_scopes
            (scope, work_id, owner, profile, channel, workspace, basis, access)
            VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            rusqlite::params![
                row.scope.0,
                row.id.to_string(),
                agent.owner,
                agent.profile.as_str(),
                agent.channel.as_str(),
                agent
                    .workspace
                    .to_str()
                    .ok_or_else(|| anyhow::anyhow!("invalid workspace"))?,
                agent.basis,
                access
            ],
        )?;
    }
    Ok(changed)
}

pub(super) fn end_attempt(
    tx: &Transaction<'_>,
    row: &WorkRow,
    attempt: Attempt,
) -> anyhow::Result<usize> {
    let state = StateColumns::from(&row.state);
    Ok(tx.execute(
        r#"UPDATE work_items SET version=:version, state=:state, consumed_seq=:consumed,
                  retries=:retries, retry_at=:retry_at, attempt_id=NULL, turn_id=NULL,
                  through_seq=NULL, wait_run_id=:run, question_id=:question_id,
                  question=:question, result_turn_id=:result, failure_reason=:failure
           WHERE scope=:scope AND work_id=:id AND version=:version-1
             AND attempt_id=:attempt AND turn_id=:turn
             AND consumed_seq=:after_seq AND through_seq=:through
             AND (SELECT effect_turn FROM work_agent_scopes
                  WHERE scope=:scope AND work_id=:id) IS :effect_turn
             AND (state='Stopping')=(:state='Cancelled')"#,
        named_params! {
            ":scope": row.scope.0,
            ":id": row.id.to_string(),
            ":version": i64::try_from(row.version)?,
            ":state": state.kind,
            ":consumed": i64::try_from(row.consumed_seq)?,
            ":retries": row.retries,
            ":retry_at": state.retry_at,
            ":run": state.wait_run,
            ":question_id": state.question_id.map(|q| q.to_string()),
            ":question": state.question,
            ":result": state.result.map(|r| r.to_string()),
            ":failure": state.failure,
            ":attempt": attempt.attempt_id.to_string(),
            ":turn": attempt.turn_id.to_string(),
            ":effect_turn": row.effect_turn.map(|id| id.to_string()),
            ":after_seq": i64::try_from(attempt.after_seq)?,
            ":through": i64::try_from(attempt.through_seq)?,
        },
    )?)
}
