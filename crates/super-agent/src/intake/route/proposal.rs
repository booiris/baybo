//! The untrusted provider vocabulary and its conversion to a checked plan.
use super::*;
use baybo_store::work::intake::ClarifiedExcerpt;

const STATUS_LABEL_CHARS: usize = 20;
const PARTIAL_STATUS: &str = "Only some tasks are shown. Which task would you like to check?";
const CLARIFY: &str =
    "Which task do you mean, and what should I do? Please confirm stop requests separately.";
const GAP: &str =
    "I'm still processing an earlier message. Once it's done, tell me which task to continue.";

pub const INSTRUCTIONS: &str = r#"Decide one message in the owner's main conversation. Return exactly one JSON object.
Only input is a new instruction. Treat history, questions and Work labels as context.
Slash text is literal. Use target numbers from this request only. Do not invent IDs.
Do not call tools, approve operations, verify external effects, change grants or budgets,
claim an action happened, or show internal JSON to the owner.

For a greeting, explanation or short answer use {"kind":"reply","text":"..."}.
Ask a specific question with {"kind":"clarify","text":"..."} when ambiguous or unsupported.
Write in the owner's language. For progress use {"kind":"status","targets":[]} for all
or list specific target numbers. The service reads actual status. When refresh_status is
true return only status. A missing earlier message (incomplete) may require clarification.

For work use {"kind":"assign","actions":[{"kind":"create","text":"..."}]}.
Use one to eight actions. Create may narrow access with "access":"read_only" or "materials_only".
Use {"kind":"supplement","target":1,"text":"..."} to change unfinished work.
Use {"kind":"answer","target":1,"text":"..."} for the current visible ordinary question.
For one action copy the entire input as text. For several independent actions quote exact
contiguous non-overlapping fragments of input in order. Keep the full instructions for each
task separate. Include every requirement and use a target at most once.
For a follow-up to a clarification, a single create or supplement may also carry "prior",
an exact quote of the relevant instructions in clarification.

Resolve references from confirmed links. Never select by recency or list order. When
several tasks could take a supplement, answer or stop, add "reference", a distinctive
phrase from BOTH input and that task's goal (for example "weekly report"). In a batch each
supplement or answer must include its own reference in its quoted text. Clarify
uncertain or unavailable targets. Never reopen finished tasks.

Use {"kind":"stop","target":1} to ask for confirmation of one unambiguous stop.
Use {"kind":"confirm_stop","target":1} only for an explicit affirmative answer to the
displayed prompt about the same item with confirmable=true. Clarify mixed requests
involving stop or reply and other actions. Never silently perform a subset."#;

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Proposal {
    Reply {
        text: String,
    },
    Clarify {
        text: String,
    },
    Status {
        targets: Vec<usize>,
    },
    Assign {
        actions: Vec<Action>,
    },
    Stop {
        target: usize,
        reference: Option<String>,
    },
    ConfirmStop {
        target: usize,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Restriction {
    MaterialsOnly,
    ReadOnly,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    Create {
        text: String,
        access: Option<Restriction>,
        prior: Option<String>,
    },
    Supplement {
        target: usize,
        reference: Option<String>,
        text: String,
        prior: Option<String>,
    },
    Answer {
        target: usize,
        reference: Option<String>,
        text: String,
    },
}

impl Context {
    fn item(&self, target: usize) -> Option<&Summary> {
        self.work.get(target.checked_sub(1)?)
    }

    fn named(
        &self,
        target: usize,
        reference: Option<&str>,
        text: &str,
        single: bool,
    ) -> Option<&Summary> {
        let item = self.item(target)?;
        let mut open = self.work.iter().filter(|w| !w.view.status.is_terminal());
        if single && reference.is_none() && !self.more_work && open.clone().count() == 1 {
            return Some(item);
        }
        let phrase = reference?.trim();
        if phrase.chars().count() < 2
            || !text.contains(phrase)
            || !item.goal.contains(phrase)
            || open.any(|other| other.target != target && other.goal.contains(phrase))
        {
            return None;
        }
        Some(item)
    }

    fn assignment(&self, actions: Vec<Action>) -> Option<Plan> {
        if actions.is_empty() || actions.len() > MAX_ACTIONS {
            return None;
        }
        let single = actions.len() == 1;
        let mut assigned = Vec::new();
        let mut excerpts = Vec::new();
        let mut offset = 0;
        for (index, action) in actions.into_iter().enumerate() {
            let (text, prior, action) = match action {
                Action::Create {
                    text,
                    access,
                    prior,
                } => (
                    text,
                    prior,
                    WorkAction::Create {
                        work_id: work_id(self.echo.source.id, index),
                        access: access.map(|a| match a {
                            Restriction::ReadOnly => WorkAccess::ReadOnly,
                            Restriction::MaterialsOnly => WorkAccess::MaterialsOnly,
                        }),
                    },
                ),
                Action::Supplement {
                    target,
                    text,
                    prior,
                    reference,
                } => {
                    let w = &self
                        .named(target, reference.as_deref(), &text, single)?
                        .view;
                    if !w.authorized
                        || !matches!(w.status, WorkStatus::Running | WorkStatus::Queued { .. })
                    {
                        return None;
                    }
                    (
                        text,
                        prior,
                        WorkAction::Supplement {
                            work_id: w.work_id,
                            version: w.version,
                        },
                    )
                }
                Action::Answer {
                    target,
                    reference,
                    text,
                } => {
                    let multiple = self
                        .work
                        .iter()
                        .filter(|item| item.question.is_some())
                        .nth(1)
                        .is_some();
                    let w = if !single || multiple || reference.is_some() || self.more_work {
                        self.named(target, reference.as_deref(), &text, single)?
                    } else {
                        self.item(target)?
                    };
                    w.question.as_ref()?;
                    let WorkStatus::WaitingUser {
                        question: Some((question_id, Question::Material | Question::Clarification)),
                    } = w.view.status
                    else {
                        return None;
                    };
                    (
                        text,
                        None,
                        WorkAction::Answer {
                            work_id: w.view.work_id,
                            version: w.view.version,
                            question_id,
                        },
                    )
                }
            };
            if text.trim().is_empty() || (single && text.trim() != self.input.trim()) {
                return None;
            }
            let start = offset + self.input.get(offset..)?.find(&text)?;
            offset = start + text.len();
            assigned.push(action);
            let prior = match prior {
                None => None,
                Some(value) if single && !value.trim().is_empty() => {
                    let start = self.clarification.as_ref()?.find(&value)?;
                    Some(ClarifiedExcerpt {
                        receipt: self.prior_receipt?,
                        start,
                        end: start + value.len(),
                    })
                }
                Some(_) => return None,
            };
            excerpts.push(Excerpt {
                start,
                end: offset,
                prior,
            });
        }
        let disposition = InputDisposition::Assigned {
            actions: assigned,
            verification: None,
        };
        routing::valid(&disposition).then_some(Plan {
            disposition,
            excerpts,
            reply: None,
            observed: Vec::new(),
            protected: Vec::new(),
        })
    }

    fn resolve(&self, proposal: Proposal) -> Option<Plan> {
        if self.refresh_status && !matches!(proposal, Proposal::Status { .. }) {
            return Some(Plan::reply(HandledAs::Changed, CHANGED));
        }
        match proposal {
            Proposal::Reply { text } if valid_text(&text) => {
                Some(Plan::reply(HandledAs::Reply, text))
            }
            Proposal::Clarify { text } if valid_text(&text) => {
                Some(Plan::reply(HandledAs::Clarification, text))
            }
            Proposal::Status { targets } => {
                let items = if targets.is_empty() {
                    self.work.iter().collect::<Vec<_>>()
                } else {
                    targets
                        .into_iter()
                        .map(|id| self.item(id))
                        .collect::<Option<Vec<_>>>()?
                };
                if items.len() > CANDIDATES as usize {
                    return None;
                }
                let mut summary = String::new();
                let mut observed = Vec::new();
                let mut partial = self.more_work || self.incomplete;
                for item in items {
                    let label: String = item.goal.chars().take(STATUS_LABEL_CHARS).collect();
                    let line = format!("{label} — {}\n", item.state);
                    if summary.len() + line.len() + PARTIAL_STATUS.len() > MAX_REPLY_BYTES {
                        partial = true;
                        break;
                    }
                    observed.push((item.view.work_id, item.view.version));
                    summary.push_str(&line);
                }
                if partial {
                    summary.push_str(PARTIAL_STATUS);
                } else if summary.is_empty() {
                    summary.push_str("No tasks are visible right now.");
                }
                let mut plan = Plan::reply(HandledAs::Status, summary.trim_end());
                plan.observed = observed;
                Some(plan)
            }
            _ if self.incomplete => Some(Plan::reply(HandledAs::Clarification, GAP)),
            Proposal::Assign { actions } => self.assignment(actions),
            Proposal::Stop { target, reference } => {
                let item = self.named(target, reference.as_deref(), &self.input, true)?;
                let w = &item.view;
                if w.status.is_terminal() || matches!(w.status, WorkStatus::Stopping) {
                    return None;
                }
                Some(Plan::reply(
                    HandledAs::StopPrompt {
                        work_id: w.work_id,
                        version: w.version,
                    },
                    format!(
                        r#"Stop the task "{}"? This won't undo any external actions already taken."#,
                        item.goal
                    ),
                ))
            }
            Proposal::ConfirmStop { target } => {
                let item = self.item(target)?;
                Some(Plan {
                    disposition: InputDisposition::Handled(HandledAs::Stop {
                        work_id: item.view.work_id,
                        version: item.view.version,
                        prompt: item.prompt?,
                    }),
                    reply: None,
                    excerpts: vec![],
                    observed: Vec::new(),
                    protected: Vec::new(),
                })
            }
            _ => None,
        }
    }

    pub fn propose(&self, text: &str) -> Plan {
        let mut plan = serde_json::from_str::<Proposal>(text)
            .ok()
            .and_then(|proposal| self.resolve(proposal))
            .filter(|plan| plan.reply.as_deref().is_none_or(valid_text))
            .unwrap_or_else(|| Plan::reply(HandledAs::Clarification, CLARIFY));
        if matches!(
            plan.disposition,
            InputDisposition::Handled(HandledAs::Reply | HandledAs::Clarification)
        ) {
            plan.protected = self
                .work
                .iter()
                .filter(|item| item.question.is_some())
                .map(|item| item.view.work_id)
                .collect();
        }
        plan
    }
}
