//! Owner routing. A model can select only local candidates and quote owner material.
use super::*;
use baybo_model::{TriggerKind, TurnId};
use baybo_store::work::intake::ReplyEvidence;
use baybo_turn::{SuperAgentRouteInput, Turn, TurnInput, TurnLifecycle, TurnOutput, TurnStatus};
use serde::{Deserialize, Serialize};

mod history;
mod proposal;

pub use proposal::INSTRUCTIONS;

pub const HISTORY_ROWS: usize = 24;
pub const MAX_ATTEMPTS: u8 = 3;
const CANDIDATES: u32 = 64;
const LABEL_CHARS: usize = 96;
const HISTORY_CHARS: usize = 512;
const MAX_ACTIONS: usize = 8;
const MAX_REPLY_BYTES: usize = 4096;
const CANCELLED: &str = "已停止该任务。已发生的外部操作不会自动撤销。";
const FINISHED: &str = "该任务已经结束，原有结果保持不变。";
const WITHHELD: &str = "相关任务的读取权限已变更，无法显示这次回复。";
const CHANGED: &str = "任务或问题已经变化，未执行这次操作。请核对当前进度后再说明你的要求。";
const UNAVAILABLE: &str = "暂时无法理解这条消息，没有派发或停止任务。请稍后重试。";

#[derive(Serialize)]
struct Summary {
    target: usize,
    goal: String,
    state: &'static str,
    authorized: bool,
    question: Option<String>,
    confirmable: bool,
    #[serde(skip)]
    view: WorkView,
    #[serde(skip)]
    prompt: Option<EventId>,
}

#[derive(Serialize)]
struct Line {
    role: &'static str,
    text: String,
    targets: Vec<usize>,
}

#[derive(Serialize)]
pub struct Context {
    input: String,
    work: Vec<Summary>,
    history: Vec<Line>,
    clarification: Option<String>,
    #[serde(skip)]
    prior_receipt: Option<EventId>,
    incomplete: bool,
    more_work: bool,
    refresh_status: bool,
    #[serde(skip)]
    echo: EchoedInput,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    disposition: InputDisposition,
    excerpts: Vec<Excerpt>,
    reply: Option<String>,
    observed: Vec<(WorkId, u64)>,
    protected: Vec<WorkId>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredPlan {
    input: SuperAgentRouteInput,
    plan: Plan,
}

impl Plan {
    fn reply(kind: HandledAs, text: impl Into<String>) -> Self {
        Self {
            disposition: InputDisposition::Handled(kind),
            reply: Some(text.into()),
            excerpts: vec![],
            observed: Vec::new(),
            protected: Vec::new(),
        }
    }

    fn evidence(&self, turn_id: TurnId, attempt: u8) -> DecisionOrigin {
        DecisionOrigin::Route {
            turn_id,
            attempt,
            excerpts: self.excerpts.clone(),
            reply: match &self.disposition {
                InputDisposition::Assigned { .. } => None,
                InputDisposition::Handled(HandledAs::Stop { .. }) => Some(ReplyEvidence::Stop {
                    cancelled: content_digest(CANCELLED),
                    finished: content_digest(FINISHED),
                }),
                InputDisposition::Handled(_) => self.reply.as_ref().map(|text| {
                    let digest = content_digest(text);
                    if self.protected.is_empty() {
                        ReplyEvidence::Text { digest }
                    } else {
                        ReplyEvidence::Guarded {
                            digest,
                            work: self.protected.clone(),
                            denied: content_digest(WITHHELD),
                        }
                    }
                }),
            },
        }
    }

    fn from_turn(turn: &Turn) -> Result<Self> {
        let Some(TurnOutput::Structured { value }) = &turn.final_result else {
            return Err(Error::InvalidRange);
        };
        let StoredPlan { input, plan } =
            serde_json::from_value(value.clone()).map_err(|_| Error::InvalidRange)?;
        if turn.input != TurnInput::SuperAgentRoute(input) {
            return Err(Error::InvalidRange);
        }
        if !matches!(turn.status, TurnStatus::Completed)
            || (plan.reply.is_some()
                != matches!(&plan.disposition, InputDisposition::Handled(kind) if !matches!(kind, HandledAs::Stop { .. })))
            || plan.reply.as_deref().is_some_and(|text| !valid_text(text))
            || !routing::valid(&plan.disposition)
        {
            return Err(Error::InvalidRange);
        }
        Ok(plan)
    }

    pub fn reply_mut(&mut self) -> Option<&mut String> {
        self.reply.as_mut()
    }

    pub fn output(self, input: &SuperAgentRouteInput) -> Result<TurnOutput> {
        if self.reply.as_deref().is_some_and(|text| !valid_text(text)) {
            return Err(Error::InvalidRange);
        }
        let stored = StoredPlan {
            input: input.clone(),
            plan: self,
        };
        Ok(TurnOutput::Structured {
            value: serde_json::to_value(stored).map_err(|_| Error::InvalidRange)?,
        })
    }
}

fn valid_text(text: &str) -> bool {
    !text.trim().is_empty() && text.len() <= MAX_REPLY_BYTES
}

fn identity(receipt: EventId, namespace: &[u8], index: u8) -> u128 {
    let mut hash = Sha256::new();
    hash.update(namespace);
    hash.update(receipt.as_ulid().to_bytes());
    hash.update([index]);
    let mut bytes = receipt.as_ulid().to_bytes();
    // Keep the acceptance timestamp for chronological indexes.
    bytes[6..].copy_from_slice(&hash.finalize()[..10]);
    u128::from_be_bytes(bytes)
}

pub fn turn_id(receipt: EventId, attempt: u8) -> TurnId {
    TurnId::from_ulid(identity(receipt, b"route", attempt).into())
}

fn work_id(receipt: EventId, index: usize) -> WorkId {
    WorkId::from_ulid(identity(receipt, b"work", index as u8).into())
}

pub(super) fn valid_origin(decision: &SuperAgentInputDecided) -> bool {
    let DecisionOrigin::Route {
        turn_id: id,
        attempt,
        excerpts,
        reply,
    } = &decision.origin
    else {
        return cfg!(any(test, feature = "test-support"))
            || matches!(
                &decision.disposition,
                InputDisposition::Assigned {
                    verification: Some(_),
                    ..
                }
            );
    };
    if !(1..=MAX_ATTEMPTS).contains(attempt) || *id != turn_id(decision.receipt_id, *attempt) {
        return false;
    }
    match &decision.disposition {
        InputDisposition::Handled(kind) => {
            excerpts.is_empty()
                && match (kind, reply) {
                    (HandledAs::Stop { .. }, evidence) => {
                        matches!(evidence, Some(ReplyEvidence::Stop { .. }))
                    }
                    (
                        HandledAs::Reply | HandledAs::Clarification,
                        Some(ReplyEvidence::Guarded { work, .. }),
                    ) => !work.is_empty(),
                    (_, evidence) => matches!(evidence, Some(ReplyEvidence::Text { .. })),
                }
        }
        InputDisposition::Assigned {
            actions,
            verification,
        } => {
            if verification.is_some()
                || reply.is_some()
                || actions.len() > MAX_ACTIONS
                || actions.len() != excerpts.len()
            {
                return false;
            }
            let mut offset = 0;
            for (index, (action, range)) in actions.iter().zip(excerpts).enumerate() {
                if range.start < offset || range.start >= range.end || range.end > MAX_TEXT_BYTES {
                    return false;
                }
                if let Some(prior) = range.prior
                    && (actions.len() != 1
                        || matches!(action, WorkAction::Answer { .. })
                        || prior.start >= prior.end
                        || prior.end > MAX_TEXT_BYTES)
                {
                    return false;
                }
                if let WorkAction::Create { work_id: id, .. } = action
                    && *id != work_id(decision.receipt_id, index)
                {
                    return false;
                }
                offset = range.end;
            }
            true
        }
    }
}

pub enum Reply {
    Text(String),
    Stop(WorkId),
}

impl Intake {
    fn check_route(&self, echo: EchoedInput, attempt: u8, turn: &Turn) -> Result<()> {
        if turn.id != turn_id(echo.source.id, attempt)
            || turn.session_id != self.super_agent_session_id
            || turn.origin != TriggerKind::SuperAgentSession
            || !(1..=MAX_ATTEMPTS).contains(&attempt)
            || turn.parent_turn_id.is_some()
            || !matches!(&turn.input, TurnInput::SuperAgentRoute(input)
                if input.echo == echo && input.attempt == attempt && !input.context_digest.is_empty())
        {
            return Err(Error::InvalidRange);
        }
        Ok(())
    }

    async fn check_observed(&self, plan: &Plan) -> Result<()> {
        for id in &plan.protected {
            self.authorize(&self.owned(*id).await?)?;
        }
        let mut observed = plan.observed.clone();
        if let InputDisposition::Handled(
            HandledAs::StopPrompt { work_id, version }
            | HandledAs::Stop {
                work_id, version, ..
            },
        ) = plan.disposition
        {
            observed.push((work_id, version));
        }
        for (id, version) in observed {
            if self.owned(id).await?.version != version {
                return Err(Error::Conflict);
            }
        }
        Ok(())
    }

    pub async fn settle_route(
        &self,
        echo: EchoedInput,
        attempt: u8,
        turns: &TurnLifecycle,
    ) -> Result<Receipt> {
        let turn = turns
            .get(&turn_id(echo.source.id, attempt))
            .await?
            .ok_or(Error::InvalidRange)?;
        self.check_route(echo, attempt, &turn)?;
        let plan = if matches!(turn.status, TurnStatus::Completed) {
            Plan::from_turn(&turn)?
        } else if turn.is_terminal() && attempt == MAX_ATTEMPTS {
            Plan::reply(HandledAs::Unavailable, UNAVAILABLE)
        } else {
            return Err(Error::InvalidRange);
        };
        let origin = plan.evidence(turn.id, attempt);
        let decision = SuperAgentInputDecided {
            receipt_id: echo.source.id,
            ordinal: echo.ordinal,
            disposition: plan.disposition.clone(),
            origin: origin.clone(),
        };
        if !valid_origin(&decision) {
            return Err(Error::InvalidRange);
        }
        if !plan.excerpts.is_empty() {
            let text = self.read_pending(echo).await?.text;
            for &excerpt in &plan.excerpts {
                self.excerpt(&text, Some(excerpt), echo.source.position)
                    .await?;
            }
        }
        let result = match self.check_observed(&plan).await {
            Err(Error::Conflict)
                if attempt < MAX_ATTEMPTS
                    && plan.disposition == InputDisposition::Handled(HandledAs::Status) =>
            {
                return Err(Error::Conflict);
            }
            Ok(()) => self.commit_route(echo, plan.disposition, origin).await,
            Err(e) => Err(e),
        };
        match result {
            // A late answer or confirmation cannot be retargeted to a new question.
            Err(
                Error::Conflict
                | Error::InvalidInput
                | Error::BudgetExhausted
                | Error::Denied
                | Error::Grant(crate::GrantError::Denied(_)),
            ) => {
                let changed = Plan::reply(HandledAs::Changed, CHANGED);
                let origin = changed.evidence(turn.id, attempt);
                self.commit_route(echo, changed.disposition, origin).await
            }
            other => other,
        }
    }

    pub async fn decided_reply(
        &self,
        decision: &SuperAgentInputDecided,
        turns: &TurnLifecycle,
    ) -> Result<Reply> {
        let (source, _, routing) = self.routing_state(decision.receipt_id).await?;
        if routing != Routing::Decided(decision.clone()) {
            return Err(Error::InvalidRange);
        }
        let DecisionOrigin::Route {
            turn_id, attempt, ..
        } = &decision.origin
        else {
            return Err(Error::InvalidRange);
        };
        let turn = turns.get(turn_id).await?.ok_or(Error::InvalidRange)?;
        self.check_route(
            EchoedInput {
                source,
                ordinal: decision.ordinal,
            },
            *attempt,
            &turn,
        )?;
        let plan = match decision.reply().ok_or(Error::InvalidRange)? {
            HandledAs::Changed => Plan::reply(HandledAs::Changed, CHANGED),
            HandledAs::Unavailable
                if matches!(
                    turn.status,
                    TurnStatus::Failed(_) | TurnStatus::Cancelled(_)
                ) && *attempt == MAX_ATTEMPTS =>
            {
                Plan::reply(HandledAs::Unavailable, UNAVAILABLE)
            }
            _ => Plan::from_turn(&turn)?,
        };
        if plan.disposition != decision.disposition
            || plan.evidence(*turn_id, *attempt) != decision.origin
        {
            return Err(Error::InvalidRange);
        }
        for id in &plan.protected {
            match self.authorize(&self.owned(*id).await?) {
                Ok(()) => {}
                Err(Error::Denied | Error::Grant(crate::GrantError::Denied(_))) => {
                    return Ok(Reply::Text(WITHHELD.into()));
                }
                Err(error) => return Err(error),
            }
        }
        match (decision.reply(), plan.reply) {
            (Some(HandledAs::Stop { work_id, .. }), None) => {
                self.owned(work_id).await?;
                Ok(Reply::Stop(work_id))
            }
            (Some(_), Some(text)) => Ok(Reply::Text(text)),
            _ => Err(Error::InvalidRange),
        }
    }
}

pub fn stopped(state: &WorkState) -> Result<String> {
    match state {
        WorkState::Cancelled => Ok(CANCELLED.into()),
        WorkState::Done { .. } | WorkState::Failed { .. } => Ok(FINISHED.into()),
        _ => Err(Error::Contended),
    }
}
