use std::collections::HashSet;

use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Routing {
    AwaitingEcho,
    Ready(EchoedInput),
    Decided(SuperAgentInputDecided),
}

pub(super) fn valid(disposition: &InputDisposition) -> bool {
    match disposition {
        InputDisposition::Handled(_) => true,
        InputDisposition::Assigned {
            actions,
            verification,
        } => {
            let mut seen = HashSet::new();
            !actions.is_empty()
                && actions.iter().all(|action| seen.insert(action.work_id()))
                && (verification.is_none()
                    || matches!(actions.as_slice(), [WorkAction::Answer { .. }]))
        }
    }
}

impl Intake {
    /// A transient page, ordered by acceptance. Restart each pass at zero so
    /// an earlier receipt whose echo was late is eligible on the next pass.
    pub async fn pending_inputs(
        &self,
        after: EventPosition,
        limit: u32,
    ) -> Result<Vec<EchoedInput>> {
        if after.0 < 0 || !(1..=MAX_PAGE_SIZE).contains(&limit) {
            return Err(Error::InvalidRequest);
        }
        Ok(self
            .config
            .manager
            .store
            .pending_inputs(
                self.scope(),
                self.owner(),
                self.super_agent_session_id(),
                after,
                limit,
            )
            .await?)
    }

    pub(super) async fn routing_state(
        &self,
        id: EventId,
    ) -> Result<(EventRef, SuperAgentInputAccepted, Routing)> {
        let (source, input) = self.accepted_event(id).await?.ok_or(Error::NotFound)?;
        let snapshot = self.snapshot(&input).await?;
        let state = match (snapshot.decision, snapshot.ordinal) {
            (Some(decision), _) => Routing::Decided(decision),
            (None, Some(ordinal)) => Routing::Ready(EchoedInput { source, ordinal }),
            (None, None) => Routing::AwaitingEcho,
        };
        Ok((source, input, state))
    }

    pub async fn routing(&self, id: EventId) -> Result<Routing> {
        Ok(self.routing_state(id).await?.2)
    }

    pub async fn read_pending(&self, echo: EchoedInput) -> Result<AcceptedInput> {
        let (_, input, state) = self.routing_state(echo.source.id).await?;
        if state != Routing::Ready(echo) {
            return Err(Error::InvalidInput);
        }
        self.material(input).await
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn handle_input(&self, echo: EchoedInput, outcome: HandledAs) -> Result<Receipt> {
        self.decide(echo, InputDisposition::Handled(outcome)).await
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn assign_input(
        &self,
        echo: EchoedInput,
        actions: Vec<WorkAction>,
    ) -> Result<Receipt> {
        self.decide(
            echo,
            InputDisposition::Assigned {
                actions,
                verification: None,
            },
        )
        .await
    }

    /// Trusted owner evidence only. Never infer this operation from message text.
    pub async fn confirm_effect(
        &self,
        echo: EchoedInput,
        work_id: WorkId,
        version: u64,
        question_id: AttemptId,
        evidence: EffectEvidence,
    ) -> Result<Receipt> {
        self.decide(
            echo,
            InputDisposition::Assigned {
                actions: vec![WorkAction::Answer {
                    work_id,
                    version,
                    question_id,
                }],
                verification: Some(evidence),
            },
        )
        .await
    }

    async fn decide(&self, echo: EchoedInput, disposition: InputDisposition) -> Result<Receipt> {
        self.commit_route(echo, disposition, DecisionOrigin::Trusted)
            .await
    }

    pub(super) async fn commit_route(
        &self,
        echo: EchoedInput,
        disposition: InputDisposition,
        origin: DecisionOrigin,
    ) -> Result<Receipt> {
        if !valid(&disposition) {
            return Err(Error::InvalidInput);
        }
        let receipt_id = echo.source.id;
        let decision = SuperAgentInputDecided {
            receipt_id,
            ordinal: echo.ordinal,
            disposition,
            origin,
        };
        let (source, input, state) = self.routing_state(receipt_id).await?;
        if source != echo.source {
            return Err(Error::InvalidInput);
        }
        let receipt = Receipt {
            receipt_id,
            work_ids: decision
                .disposition
                .actions()
                .iter()
                .map(|action| action.work_id())
                .collect(),
        };
        match state {
            Routing::Decided(saved) if saved == decision => return Ok(receipt),
            Routing::Decided(_) => return Err(Error::DecisionConflict),
            Routing::Ready(ready) if ready == echo => {}
            _ => return Err(Error::InvalidInput),
        }
        if let Err(error) = self.commit_decision(&input, &decision).await {
            // Another writer may have closed the same question while we planned.
            return match self.routing(receipt_id).await? {
                Routing::Decided(saved) if saved == decision => Ok(receipt),
                Routing::Decided(_) => Err(Error::DecisionConflict),
                _ => Err(error),
            };
        }
        self.config.manager.session_wake().notify_one();
        Ok(receipt)
    }

    async fn commit_decision(
        &self,
        input: &SuperAgentInputAccepted,
        decision: &SuperAgentInputDecided,
    ) -> Result<()> {
        let mut writes = Vec::new();
        if let InputDisposition::Assigned {
            actions,
            verification,
        } = &decision.disposition
        {
            for action in actions {
                writes.push(self.plan(input.receipt_id, *action, *verification).await?);
            }
            for (row, _) in &writes {
                self.authorize(row)?;
            }
        } else if let Some(HandledAs::Stop {
            work_id, version, ..
        }) = decision.reply()
        {
            let mut row = self.owned(work_id).await?;
            if row.version != version {
                return Err(Error::Conflict);
            }
            let change = SuperAgentManager::plan_stop(&mut row).ok_or(Error::Conflict)?;
            writes.push((row, change));
        }
        match self
            .config
            .manager
            .store
            .decide_input(
                self.scope(),
                input,
                decision,
                writes,
                self.config.limits.open_work,
                Utc::now(),
            )
            .await?
        {
            Commit::Saved => Ok(()),
            Commit::AtCapacity => Err(Error::Full),
            Commit::Stale => Err(Error::Conflict),
        }
    }

    async fn plan(
        &self,
        source: EventId,
        action: WorkAction,
        evidence: Option<EffectEvidence>,
    ) -> Result<(WorkRow, WorkChange)> {
        let id = action.work_id();
        let now = Utc::now();
        let (version, answer) = match action {
            WorkAction::Create { access, .. } => {
                let spec = WorkSpec {
                    goal: source,
                    required: Deliverable::Summary,
                    super_agent_session_id: self.super_agent_session_id.clone(),
                    grant: self.new_grant(id, access, now)?,
                    notify: true,
                    attempt_limit: self.config.attempt_limit.get(),
                    calls_per_attempt: self.config.calls_per_attempt,
                    retry_limit: self.config.retry_limit,
                };
                return Ok((
                    self.config.manager.new_row(id, spec, now)?,
                    WorkChange::Create(source),
                ));
            }
            WorkAction::Supplement { version, .. } => (version, None),
            WorkAction::Answer {
                version,
                question_id,
                ..
            } => (version, Some(question_id)),
        };
        let mut row = self.owned(id).await?;
        if row.version != version {
            return Err(Error::Conflict);
        }
        self.authorize(&row)?;
        let verify = matches!(
            row.state,
            WorkState::WaitingUser {
                question: Question::VerifyEffects,
                ..
            }
        );
        if verify != evidence.is_some() {
            return Err(Error::InvalidInput);
        }
        if evidence == Some(EffectEvidence::ConfirmedApplied)
            && row.spec.grant.agent.access == WorkAccess::Inherit
        {
            row.spec.grant.agent.access = WorkAccess::ReadOnly;
        }
        let change = SuperAgentManager::add_source(&mut row, source, answer, None, now)?;
        if answer.is_none()
            && row.input_seq - row.consumed_seq > u64::from(self.config.limits.pending_per_work)
        {
            return Err(Error::Full);
        }
        Ok((row, change))
    }
}
