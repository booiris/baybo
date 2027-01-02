//! A single foreground slot. It never owns a Worker permit or the inbox wake.
use super::*;
use baybo_model::{ChannelType, TurnId, event_log::EventPosition};
use baybo_super_agent::intake::{EchoedInput, MAX_PAGE_SIZE, Routing, route};
use baybo_turn::{Turn, TurnSpec, TurnStatus};

pub(super) const STOP_BUDGET: Duration = Duration::from_secs(1);

pub(super) struct Dispatcher {
    control: WorkControl,
    inbox: SuperAgentSessionInbox,
    intake: Intake,
    poll: Duration,
    exited: HashMap<TurnId, TurnSpec>,
}

impl Dispatcher {
    pub(super) fn new(
        control: WorkControl,
        inbox: SuperAgentSessionInbox,
        intake: Intake,
        poll: Duration,
    ) -> Self {
        Self {
            control,
            inbox,
            intake,
            poll,
            exited: HashMap::new(),
        }
    }

    pub(super) async fn run(mut self) {
        let shutdown = self.control.0.shutdown.clone();
        while !shutdown.is_cancelled() {
            let mut delay = self.poll;
            if self.scan(&mut delay).await.is_err() {
                warn!("owner route scan unavailable");
            }
            tokio::select! {
                _=shutdown.cancelled()=>return,
                _=self.inbox.echoed()=>{},
                _=tokio::time::sleep(delay)=>{},
            }
        }
    }

    async fn scan(&mut self, delay: &mut Duration) -> Result<()> {
        let mut after = EventPosition::default();
        loop {
            let page = self.intake.pending_inputs(after, MAX_PAGE_SIZE).await?;
            let full = page.len() == MAX_PAGE_SIZE as usize;
            for echo in page {
                if self.control.0.shutdown.is_cancelled() {
                    return Ok(());
                }
                after = echo.source.position;
                if self.process(echo, delay).await.is_err() {
                    warn!(receipt=%echo.source.id,"owner decision pending");
                }
            }
            if !full {
                return Ok(());
            }
        }
    }

    async fn terminal_attempt(
        &mut self,
        echo: EchoedInput,
        attempt: u8,
        refresh_status: bool,
    ) -> Result<Option<Turn>> {
        let worker = &self.control.0.worker.config;
        let turns = worker.turns();
        let shutdown = &self.control.0.shutdown;
        let id = route::turn_id(echo.source.id, attempt);
        let mut turn = match turns.get(&id).await? {
            Some(turn) => turn,
            None => {
                let history = worker
                    .sessions
                    .chat_history(
                        self.intake.super_agent_session_id(),
                        &ChannelType::owner(),
                        self.intake.owner(),
                    )
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("owner session unavailable"))?;
                let rows = history
                    .tail(Some(echo.ordinal), route::HISTORY_ROWS)
                    .await?;
                let context = self
                    .intake
                    .route_context(echo, rows, refresh_status)
                    .await?;
                if shutdown.is_cancelled() {
                    return Ok(None);
                }
                if let Some(spec) = self.inbox.route(context, attempt, shutdown.clone()).await? {
                    self.exited.insert(id, spec);
                }
                if shutdown.is_cancelled() {
                    return Ok(None);
                }
                turns.get(&id).await?.ok_or(SuperAgentError::InvalidRange)?
            }
        };
        if !turn.is_terminal() {
            let Some(spec) = self.exited.get(&id) else {
                return Ok(None);
            };
            ensure!(
                turn.id == id && turn.matches_spec(spec),
                "route identity mismatch"
            );
            if turns.is_execution_tracked(&id) || !turns.list_children(&id).await?.is_empty() {
                return Ok(None);
            }
            worker
                .recovery
                .recover_exited_turn(&turn, CancelReason::SystemCrash)
                .await;
            turn = turns.get(&id).await?.ok_or(SuperAgentError::InvalidRange)?;
            if !turn.is_terminal() {
                return Ok(None);
            }
        }
        self.exited.remove(&id);
        Ok(Some(turn))
    }

    async fn process(&mut self, echo: EchoedInput, delay: &mut Duration) -> Result<()> {
        let mut refresh_status = false;
        for attempt in 1..=route::MAX_ATTEMPTS {
            let Some(turn) = self.terminal_attempt(echo, attempt, refresh_status).await? else {
                return Ok(());
            };
            if !matches!(turn.status, TurnStatus::Completed) && attempt < route::MAX_ATTEMPTS {
                let backoff = chrono::Duration::seconds(1 << (attempt - 1));
                let next = turn.ended_at.unwrap_or(turn.created_at) + backoff;
                if let Ok(wait) = (next - Utc::now()).to_std() {
                    *delay = (*delay).min(wait);
                    return Ok(());
                }
                continue;
            }
            let turns = self.control.0.worker.config.turns();
            let assigned = match self.intake.settle_route(echo, attempt, turns).await {
                Ok(receipt) => !receipt.work_ids.is_empty(),
                Err(SuperAgentError::Conflict) if attempt < route::MAX_ATTEMPTS => {
                    refresh_status = true;
                    continue;
                }
                Err(SuperAgentError::DecisionConflict) => {
                    let Routing::Decided(winner) = self.intake.routing(echo.source.id).await?
                    else {
                        return Err(SuperAgentError::DecisionConflict.into());
                    };
                    !winner.disposition.actions().is_empty()
                }
                Err(e) => return Err(e.into()),
            };
            if assigned {
                self.control.wake();
            }
            return Ok(());
        }
        Ok(())
    }
}
