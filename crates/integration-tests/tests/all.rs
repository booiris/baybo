// Aggregator: each sibling file is mounted as a module so the harness
// links once. See the Cargo.toml `autotests = false` rationale.

#[path = "agent_loop_e2e.rs"]
mod agent_loop_e2e;
#[path = "channel_registration.rs"]
mod channel_registration;
#[path = "context_compression_e2e.rs"]
mod context_compression_e2e;
#[path = "human_ask_e2e.rs"]
mod human_ask_e2e;
#[path = "human_ask_restart_e2e.rs"]
mod human_ask_restart_e2e;
#[path = "human_ask_settle_e2e.rs"]
mod human_ask_settle_e2e;
#[path = "security_pipeline.rs"]
mod security_pipeline;
#[path = "smoke.rs"]
mod smoke;
#[path = "streaming_safety.rs"]
mod streaming_safety;
#[path = "super_agent_session.rs"]
mod super_agent_session;
#[path = "tool_boundary.rs"]
mod tool_boundary;
#[path = "tool_concurrency.rs"]
mod tool_concurrency;
#[path = "turn_cancel.rs"]
mod turn_cancel;
#[path = "vault_rotation_e2e.rs"]
mod vault_rotation_e2e;
