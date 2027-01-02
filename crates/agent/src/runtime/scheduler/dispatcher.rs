//! A single foreground slot. It never owns a Worker permit or the inbox wake.
use super::*;
use baybo_model::{ChannelType, event_log::EventPosition};
use baybo_super_agent::intake::{EchoedInput, MAX_PAGE_SIZE, Routing, route};
use baybo_turn::TurnStatus;

pub(super) const STOP_BUDGET: Duration = Duration::from_secs(1);

pub(super) struct Dispatcher {
    control: WorkControl,
    inbox: SuperAgentSessionInbox,
    intake: Intake,
    poll: Duration,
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
        }
    }

    pub(super) async fn run(self) {
        let shutdown = &self.control.0.shutdown;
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

    async fn scan(&self, delay: &mut Duration) -> Result<()> {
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

    async fn process(&self, echo: EchoedInput, delay: &mut Duration) -> Result<()> {
        let worker = &self.control.0.worker.config;
        let turns = worker.turns();
        let shutdown = &self.control.0.shutdown;
        let mut refresh_status = false;
        for attempt in 1..=route::MAX_ATTEMPTS {
            let id = route::turn_id(echo.source.id, attempt);
            let turn = match turns.get(&id).await? {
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
                        return Ok(());
                    }
                    let result = self.inbox.route(context, attempt, shutdown.clone()).await;
                    if shutdown.is_cancelled() {
                        return Ok(());
                    }
                    match turns.get(&id).await? {
                        Some(turn) => turn,
                        None => return result,
                    }
                }
            };
            if !turn.is_terminal() {
                return Ok(());
            }
            if !matches!(turn.status, TurnStatus::Completed) && attempt < route::MAX_ATTEMPTS {
                let backoff = chrono::Duration::seconds(1 << (attempt - 1));
                let next = turn.ended_at.unwrap_or(turn.created_at) + backoff;
                if let Ok(wait) = (next - Utc::now()).to_std() {
                    *delay = (*delay).min(wait);
                    return Ok(());
                }
                continue;
            }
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
