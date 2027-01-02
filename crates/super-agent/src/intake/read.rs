use baybo_store::work::WorkInputAssigned;

use super::*;
use crate::{Failure, Verification};

pub const MAX_PAGE_SIZE: u32 = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkStatus {
    Queued {
        retry_at: DateTime<Utc>,
    },
    Running,
    WaitingUser {
        question: Option<(AttemptId, Question)>,
    },
    WaitingEvent,
    Stopping,
    Done {
        deliverable: Option<Deliverable>,
    },
    Failed {
        reason: Failure,
        needs_effect_verification: bool,
    },
    Cancelled {
        needs_effect_verification: bool,
    },
}

impl WorkStatus {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Cancelled { .. } | Self::Done { .. } | Self::Failed { .. }
        )
    }
}

#[derive(Debug)]
pub struct WorkView {
    pub work_id: WorkId,
    pub trigger_event_id: EventId,
    pub version: u64,
    pub access: WorkAccess,
    pub authorized: bool,
    pub input_seq: u64,
    pub consumed_seq: u64,
    pub remaining: u32,
    pub status: WorkStatus,
}

pub struct WorkPage {
    pub items: Vec<WorkView>,
    pub next_cursor: Option<WorkId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputState {
    Pending,
    Handled,
    Assigned,
}

pub struct ReceiptProgress {
    pub receipt: Receipt,
    pub state: InputState,
    pub work: Vec<WorkView>,
}

impl Receipt {
    pub(super) fn from_snapshot(receipt_id: EventId, snapshot: &InputSnapshot) -> Self {
        Self {
            receipt_id,
            work_ids: snapshot.assignments.iter().map(|(_, row)| row.id).collect(),
        }
    }
}

pub struct AcceptedInput {
    pub receipt_id: EventId,
    pub owner: String,
    pub super_agent_session_id: SessionId,
    pub client_event_id: String,
    pub text: String,
}

struct AssignedInput {
    input: SuperAgentInputAccepted,
    assignment: WorkInputAssigned,
    position: EventPosition,
    row: WorkRow,
    disposition: InputDisposition,
    excerpt: Option<Excerpt>,
}

fn matches_assignment(
    input: &SuperAgentInputAccepted,
    action: WorkAction,
    assignment: &WorkInputAssigned,
    row: &WorkRow,
) -> bool {
    if !input.matches_work(row)
        || action.work_id() != row.id
        || assignment.work_id != row.id
        || assignment.source_event_id != input.receipt_id
    {
        return false;
    }
    match action {
        WorkAction::Create { access, .. } => {
            row.spec.goal == input.receipt_id
                && assignment.input_seq == 1
                && access.is_none_or(|limit| limit.permits(row.spec.grant.agent.access))
        }
        WorkAction::Supplement { version, .. } | WorkAction::Answer { version, .. } => {
            row.version > version && assignment.input_seq > 1 && row.spec.goal != input.receipt_id
        }
    }
}

impl Intake {
    pub(super) fn view(&self, row: WorkRow) -> WorkView {
        let authorized = self.authorize(&row).is_ok();
        let status = match row.state {
            WorkState::Queued { retry_at } => WorkStatus::Queued { retry_at },
            WorkState::Running { .. } => WorkStatus::Running,
            WorkState::WaitingUser {
                question_id,
                question,
            } => WorkStatus::WaitingUser {
                question: authorized.then_some((question_id, question)),
            },
            WorkState::WaitingEvent { .. } => WorkStatus::WaitingEvent,
            WorkState::Stopping { .. } => WorkStatus::Stopping,
            WorkState::Done { .. } => WorkStatus::Done {
                deliverable: authorized.then_some(row.spec.required),
            },
            WorkState::Failed { reason } => WorkStatus::Failed {
                reason,
                needs_effect_verification: row.denial.is_some_and(|d| d.verify_effects.is_some()),
            },
            WorkState::Cancelled => WorkStatus::Cancelled {
                needs_effect_verification: row.effect_turn.is_some(),
            },
        };
        WorkView {
            work_id: row.id,
            trigger_event_id: row.spec.goal,
            version: row.version,
            access: row.spec.grant.agent.access,
            authorized,
            input_seq: row.input_seq,
            consumed_seq: row.consumed_seq,
            remaining: row.remaining,
            status,
        }
    }

    pub async fn work(&self, id: WorkId) -> Result<WorkView> {
        Ok(self.view(self.owned(id).await?))
    }

    pub async fn page(&self, after: Option<WorkId>, limit: u32) -> Result<WorkPage> {
        if !(1..=MAX_PAGE_SIZE).contains(&limit) {
            return Err(Error::InvalidRequest);
        }
        let mut rows = self
            .config
            .manager
            .store
            .page(
                self.scope(),
                self.owner(),
                self.super_agent_session_id(),
                after,
                limit + 1,
            )
            .await?;
        let next_cursor = if rows.len() > limit as usize {
            rows.pop();
            rows.last().map(|row| row.id)
        } else {
            None
        };
        Ok(WorkPage {
            items: rows.into_iter().map(|row| self.view(row)).collect(),
            next_cursor,
        })
    }

    pub async fn material_usage(&self) -> Result<MaterialUsage> {
        Ok(self
            .config
            .manager
            .store
            .material_usage(self.scope())
            .await?)
    }

    pub(super) fn check_recipient(&self, input: &SuperAgentInputAccepted) -> Result<()> {
        if !input.matches_recipient(self.super_agent_session_id(), self.owner()) {
            return Err(Error::NotFound);
        }
        Ok(())
    }

    pub(super) async fn accepted_event(
        &self,
        id: EventId,
    ) -> Result<Option<(EventRef, SuperAgentInputAccepted)>> {
        let Some(source) = self.config.manager.store.source(self.scope(), id).await? else {
            return Ok(None);
        };
        let Some(input) = source
            .decode::<SuperAgentInputAccepted>()
            .map_err(|_| Error::InvalidRange)?
        else {
            return Ok(None);
        };
        if !input.matches_source(&source) {
            return Err(Error::InvalidRange);
        }
        self.check_recipient(&input)?;
        Ok(Some((source.reference, input)))
    }

    /// The session consumer can recover an owner's own message before routing
    /// and after execution authority expires. Only the persisted fact is trusted.
    pub async fn read_accepted_input(
        &self,
        reference: EventRef,
        expected: &SuperAgentInputAccepted,
    ) -> Result<AcceptedInput> {
        let (stored, input) = self
            .accepted_event(reference.id)
            .await?
            .ok_or(Error::NotFound)?;
        if stored != reference || &input != expected {
            return Err(Error::InvalidRange);
        }
        self.material(input).await
    }

    pub(super) async fn material(&self, input: SuperAgentInputAccepted) -> Result<AcceptedInput> {
        let text = self
            .config
            .manager
            .store
            .read_input(self.scope(), &input)
            .await?
            .ok_or(Error::NotFound)?;
        Ok(AcceptedInput {
            receipt_id: input.receipt_id,
            owner: input.owner,
            super_agent_session_id: input.super_agent_session_id,
            client_event_id: input.client_event_id,
            text,
        })
    }

    pub(super) async fn snapshot(&self, input: &SuperAgentInputAccepted) -> Result<InputSnapshot> {
        let snapshot = self
            .config
            .manager
            .store
            .input_snapshot(self.scope(), input)
            .await?;
        let actions = match &snapshot.decision {
            Some(decision) => {
                if !super::routing::valid(&decision.disposition)
                    || !super::route::valid_origin(decision)
                {
                    return Err(Error::InvalidRange);
                }
                decision.disposition.actions()
            }
            None => &[],
        };
        if actions.len() != snapshot.assignments.len()
            || !actions
                .iter()
                .zip(&snapshot.assignments)
                .all(|(action, (assignment, row))| {
                    matches_assignment(input, *action, assignment, row)
                })
        {
            return Err(Error::InvalidRange);
        }
        Ok(snapshot)
    }

    pub async fn receipt(&self, id: EventId) -> Result<ReceiptProgress> {
        let (_, input) = self.accepted_event(id).await?.ok_or(Error::NotFound)?;
        let snapshot = self.snapshot(&input).await?;
        Ok(ReceiptProgress {
            receipt: Receipt::from_snapshot(id, &snapshot),
            state: match snapshot.decision.map(|d| d.disposition) {
                None => InputState::Pending,
                Some(InputDisposition::Handled(_)) => InputState::Handled,
                Some(InputDisposition::Assigned { .. }) => InputState::Assigned,
            },
            work: snapshot
                .assignments
                .into_iter()
                .map(|(_, row)| self.view(row))
                .collect(),
        })
    }

    async fn assigned(&self, work: WorkId, source: EventId) -> Result<Option<AssignedInput>> {
        let Some((event, input)) = self.accepted_event(source).await? else {
            return Ok(None);
        };
        let snapshot = self.snapshot(&input).await?;
        let Some(decision) = snapshot.decision else {
            return Ok(None);
        };
        Ok(snapshot
            .assignments
            .into_iter()
            .enumerate()
            .find(|(_, (_, row))| row.id == work)
            .map(|(index, (assignment, row))| AssignedInput {
                position: event.position,
                excerpt: match decision.origin {
                    DecisionOrigin::Route { excerpts, .. } => excerpts.get(index).copied(),
                    DecisionOrigin::Trusted => None,
                },
                input,
                assignment,
                row,
                disposition: decision.disposition,
            }))
    }

    /// Read only the goal and assignments visible to the currently running attempt.
    pub async fn read_input(&self, work: WorkId, source: EventId) -> Result<Option<String>> {
        let Some(AssignedInput {
            input,
            assignment,
            row,
            excerpt,
            position,
            ..
        }) = self.assigned(work, source).await?
        else {
            return Ok(None);
        };
        let WorkState::Running { active } = row.state else {
            return Ok(None);
        };
        if source != row.spec.goal
            && (assignment.input_seq <= active.after_seq
                || assignment.input_seq > active.through_seq)
        {
            return Ok(None);
        }
        self.text(&row, &input, excerpt, position).await
    }

    pub async fn read_verification(
        &self,
        work: WorkId,
        proof: &Verification,
    ) -> Result<Option<String>> {
        let Some(AssignedInput {
            input,
            assignment,
            row,
            excerpt: None,
            position,
            disposition:
                InputDisposition::Assigned {
                    actions,
                    verification: Some(evidence),
                },
        }) = self.assigned(work, proof.answer.source_event_id).await?
        else {
            return Ok(None);
        };
        if !matches!(actions.as_slice(), [WorkAction::Answer { work_id, question_id, .. }] if *work_id == work && *question_id == proof.question_id)
            || assignment != proof.answer
            || (evidence == EffectEvidence::ConfirmedApplied
                && row.spec.grant.agent.access == WorkAccess::Inherit)
        {
            return Ok(None);
        }
        let WorkState::Running { active } = row.state else {
            return Ok(None);
        };
        let request = self.config.manager.request(&row, active).await?;
        if request.verification.as_ref() != Some(proof) {
            return Ok(None);
        }
        let label = match evidence {
            EffectEvidence::ConfirmedApplied => {
                "Owner confirmed the effect occurred. Only verify and summarize it. Do not repeat the operation."
            }
            EffectEvidence::ConfirmedNotApplied => "Owner confirmed the effect did not occur.",
        };
        Ok(self
            .text(&row, &input, None, position)
            .await?
            .map(|text| format!("{label} {text}")))
    }

    pub(super) async fn route_goal(&self, row: &WorkRow) -> Result<String> {
        let assigned = self
            .assigned(row.id, row.spec.goal)
            .await?
            .ok_or(Error::InvalidRange)?;
        let text = self.material(assigned.input).await?.text;
        self.excerpt(&text, assigned.excerpt, assigned.position)
            .await
    }

    pub(super) async fn excerpt(
        &self,
        text: &str,
        excerpt: Option<Excerpt>,
        position: EventPosition,
    ) -> Result<String> {
        let Some(range) = excerpt else {
            return Ok(text.to_owned());
        };
        let current = text
            .get(range.start..range.end)
            .filter(|s| !s.trim().is_empty())
            .ok_or(Error::InvalidRange)?;
        let Some(prior) = range.prior else {
            return Ok(current.to_owned());
        };
        let (source, input, routing) = self.routing_state(prior.receipt).await?;
        if source.position >= position
            || !matches!(routing, Routing::Decided(d) if d.reply() == Some(HandledAs::Clarification))
        {
            return Err(Error::InvalidRange);
        }
        let material = self.material(input).await?;
        let earlier = material
            .text
            .get(prior.start..prior.end)
            .filter(|s| !s.trim().is_empty())
            .ok_or(Error::InvalidRange)?;
        Ok(format!("{earlier}\n{current}"))
    }

    async fn text(
        &self,
        row: &WorkRow,
        input: &SuperAgentInputAccepted,
        excerpt: Option<Excerpt>,
        position: EventPosition,
    ) -> Result<Option<String>> {
        self.authorize(row)?;
        let text = self
            .config
            .manager
            .store
            .read_input(self.scope(), input)
            .await?;
        let text = match text {
            Some(text) => Some(self.excerpt(&text, excerpt, position).await?),
            None => None,
        };
        self.authorize(row)?;
        Ok(text)
    }
}
