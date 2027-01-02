//! Execution core for one turn of the agent loop.
//!
//! Owns the LLM call → tool dispatch → response assembly pipeline plus
//! the helpers that bind LLM/cost/security/storage together for that
//! pipeline. Per-turn lifecycle scopes live in [`scope`]; the
//! cost-aware LLM call wrapper is [`billed_chat`]; the maintenance
//! companion to the inline compression flow is [`compression`].

pub mod agent_loop;
pub mod asks;
pub mod background_jobs;
pub mod billed_chat;
pub mod compression;
pub mod cron_report_turn;
pub mod error_recovery;
pub mod execution;
pub mod intake;
pub mod llm_pool;
pub(crate) mod progress_ledger;
pub mod progress_observer;
pub mod running_calls;
pub mod sandbox;
pub mod scheduler;
pub mod scope;
pub mod subagent_spawner;
pub mod title;
pub mod tool_executor;
pub mod virtual_read;
mod worker;

#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    pub use super::worker::{Delivery, Worker};
}
