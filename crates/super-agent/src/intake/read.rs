use baybo_model::AttemptId;
use baybo_model::event_log::EventRef;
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

pub struct AcceptedInput {
    pub receipt_id: EventId,
    pub owner: String,
    pub super_agent_session_id: SessionId,
    pub client_event_id: String,
    pub text: String,
}

impl Intake {
    fn view(&self, row: WorkRow) -> WorkView {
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

    async fn accepted_event(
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

    pub(super) async fn assigned_work(
        &self,
        input: &SuperAgentInputAccepted,
    ) -> Result<(Receipt, Vec<WorkRow>)> {
        let receipt_id = input.receipt_id;
        let rows = self
            .config
            .manager
            .store
            .assigned_work(self.scope(), receipt_id)
            .await?;
        if rows.iter().any(|row| !input.permits_assignment(row)) {
            return Err(Error::InvalidRange);
        }
        let work_ids = rows.iter().map(|row| row.id).collect();
        Ok((
            Receipt {
                receipt_id,
                work_ids,
            },
            rows,
        ))
    }

    pub async fn receipt(&self, id: EventId) -> Result<(Receipt, Vec<WorkView>)> {
        let (_, input) = self.accepted_event(id).await?.ok_or(Error::NotFound)?;
        let (receipt, rows) = self.assigned_work(&input).await?;
        Ok((
            receipt,
            rows.into_iter().map(|row| self.view(row)).collect(),
        ))
    }

    async fn assigned(
        &self,
        work: WorkId,
        source: EventId,
    ) -> Result<Option<(SuperAgentInputAccepted, WorkInputAssigned, WorkRow)>> {
        let Some((_, input)) = self.accepted_event(source).await? else {
            return Ok(None);
        };
        let Some(assignment) = self
            .config
            .manager
            .store
            .assignment(self.scope(), work, source)
            .await?
        else {
            return Ok(None);
        };
        let row = self.owned(work).await?;
        if !input.permits_assignment(&row)
            || assignment.source_event_id != source
            || assignment.work_id != work
            || assignment.input_seq > row.input_seq
        {
            return Ok(None);
        }
        Ok(Some((input, assignment, row)))
    }

    /// Read only the goal and assignments visible to the currently running attempt.
    pub async fn read_input(&self, work: WorkId, source: EventId) -> Result<Option<String>> {
        let Some((input, assignment, row)) = self.assigned(work, source).await? else {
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
        self.text(&row, &input).await
    }

    pub async fn read_verification(
        &self,
        work: WorkId,
        proof: &Verification,
    ) -> Result<Option<String>> {
        let Some((input, assignment, row)) =
            self.assigned(work, proof.answer.source_event_id).await?
        else {
            return Ok(None);
        };
        let InputIntent::Answer {
            work_id,
            question_id,
            evidence: Some(evidence),
        } = input.intent
        else {
            return Ok(None);
        };
        if work_id != work || question_id != proof.question_id || assignment != proof.answer {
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
            .text(&row, &input)
            .await?
            .map(|text| format!("{label} {text}")))
    }

    async fn text(&self, row: &WorkRow, input: &SuperAgentInputAccepted) -> Result<Option<String>> {
        self.authorize(row)?;
        let text = self
            .config
            .manager
            .store
            .read_input(self.scope(), input)
            .await?;
        self.authorize(row)?;
        Ok(text)
    }
}
