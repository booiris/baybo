//! Reconstruct references from verified transcript rows before this input.
use super::*;
use baybo_model::ContentBlock;
use baybo_session::{DeliveryOrigin, HistoryMessage};
use baybo_store::work::intake::RouteWindow;

fn state(status: WorkStatus) -> &'static str {
    match status {
        WorkStatus::Queued { .. } => "Queued",
        WorkStatus::Running => "Running",
        WorkStatus::WaitingUser {
            question: Some((_, Question::VerifyEffects)),
        } => "Awaiting independent verification of external actions",
        WorkStatus::WaitingUser { .. } => "Waiting for your input",
        WorkStatus::WaitingEvent => "Waiting for an event",
        WorkStatus::Stopping => "Stopping",
        WorkStatus::Cancelled { .. } => "Stopped",
        WorkStatus::Failed { .. } => "Failed",
        WorkStatus::Done { .. } => "Completed",
    }
}

impl Intake {
    pub async fn route_context(
        &self,
        echo: EchoedInput,
        history: Vec<HistoryMessage>,
        refresh_status: bool,
    ) -> Result<Context> {
        let input = self.read_pending(echo).await?.text;
        let RouteWindow {
            mut incomplete,
            work: mut rows,
            stop_prompt,
        } = self
            .config
            .manager
            .store
            .route_window(
                self.scope(),
                self.owner(),
                self.super_agent_session_id(),
                echo,
                CANDIDATES + 1,
            )
            .await?;
        let mut more_work = rows.len() > CANDIDATES as usize;
        rows.truncate(CANDIDATES as usize);
        let mut work = Vec::new();
        for row in rows {
            // Only the owner's own words identify a revoked item for stopping.
            // Never load result text, private Worker messages or tool output.
            let Ok(goal) = self.route_goal(&row).await else {
                incomplete = true;
                more_work = true;
                continue;
            };
            let goal = goal.chars().take(LABEL_CHARS).collect();
            let view = self.view(row);
            work.push(Summary {
                target: work.len() + 1,
                goal,
                state: state(view.status),
                authorized: view.authorized,
                question: None,
                confirmable: false,
                view,
                prompt: None,
            });
        }
        let mut lines = Vec::new();
        let mut pending_stop = None;
        let mut prior_receipt = None;
        let mut last_user = None;
        for row in history {
            let Some(link) = row.delivery else { continue };
            if link.ordinal >= echo.ordinal {
                continue;
            }
            let [ContentBlock::Text(text)] = row.message.content.as_slice() else {
                continue;
            };
            let mut targets = vec![];
            let text: String = text.chars().take(HISTORY_CHARS).collect();
            let role = match link.origin {
                DeliveryOrigin::SuperAgentInput => {
                    let Some((source, _)) = self.accepted_event(link.source).await? else {
                        continue;
                    };
                    if source.position >= echo.source.position {
                        continue;
                    }
                    pending_stop = None;
                    prior_receipt = None;
                    last_user = Some(link.source);
                    if let Routing::Decided(decision) = self.routing(link.source).await? {
                        for action in decision.disposition.actions() {
                            if let Some(item) =
                                work.iter().find(|w| w.view.work_id == action.work_id())
                            {
                                targets.push(item.target);
                            }
                        }
                    }
                    "user"
                }
                DeliveryOrigin::SuperAgentReply { receipt, .. } => {
                    let Some((source, _)) = self.accepted_event(receipt).await? else {
                        continue;
                    };
                    if source.position >= echo.source.position {
                        continue;
                    }
                    pending_stop = None;
                    prior_receipt = None;
                    let Routing::Decided(d) = self.routing(receipt).await? else {
                        continue;
                    };
                    if let DecisionOrigin::Route {
                        reply: Some(ReplyEvidence::Guarded { work: ids, .. }),
                        ..
                    } = &d.origin
                        && !ids.iter().all(|id| {
                            work.iter()
                                .any(|item| item.view.work_id == *id && item.authorized)
                        })
                    {
                        continue;
                    }
                    if last_user == Some(receipt) {
                        match d.reply() {
                            Some(HandledAs::StopPrompt { work_id, version })
                                if stop_prompt == Some(link.source) =>
                            {
                                pending_stop = Some((work_id, version, link.source))
                            }
                            Some(HandledAs::Clarification) => prior_receipt = Some(receipt),
                            _ => {}
                        }
                    }
                    "assistant"
                }
                DeliveryOrigin::WorkNotification { work: id, question } => {
                    let Some(w) = work.iter_mut().find(|w| w.view.work_id == id) else {
                        continue;
                    };
                    if let WorkStatus::WaitingUser {
                        question: Some((current, kind)),
                    } = w.view.status
                        && Some(current) == question
                        && kind != Question::VerifyEffects
                    {
                        w.question = Some(text);
                    }
                    continue;
                }
            };
            lines.push(Line {
                role,
                text,
                targets,
            });
        }
        if let Some((id, version, prompt)) = pending_stop
            && let Some(w) = work
                .iter_mut()
                .find(|w| w.view.work_id == id && w.view.version == version)
        {
            w.confirmable = true;
            w.prompt = Some(prompt);
        }
        Ok(Context {
            input,
            work,
            clarification: prior_receipt.and_then(|_| {
                lines
                    .iter()
                    .rev()
                    .find(|line| line.role == "user")
                    .map(|l| l.text.clone())
            }),
            prior_receipt,
            history: lines,
            incomplete,
            more_work,
            refresh_status,
            echo,
        })
    }
}

impl Context {
    pub fn request(&self, attempt: u8) -> Result<(SuperAgentRouteInput, String)> {
        let payload = serde_json::to_string(self).map_err(|_| Error::InvalidRange)?;
        let references: Vec<_> = self
            .work
            .iter()
            .map(|item| {
                let question = match item.view.status {
                    WorkStatus::WaitingUser {
                        question: Some((id, _)),
                    } if item.question.is_some() => Some(id),
                    _ => None,
                };
                (item.view.work_id, item.view.version, question, item.prompt)
            })
            .collect();
        let context = serde_json::to_string(&(&payload, references, self.prior_receipt))
            .map_err(|_| Error::InvalidRange)?;
        Ok((
            SuperAgentRouteInput {
                echo: self.echo,
                attempt,
                context_digest: content_digest(&context),
            },
            payload,
        ))
    }
}
