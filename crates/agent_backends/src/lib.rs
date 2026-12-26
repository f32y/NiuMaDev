//! Concrete agent harness drivers implementing `nmd_agent_core::agent_client::AgentClient`.

pub mod acp;
pub mod claude;
pub mod codex;
pub mod dsh;
pub mod session_logs;

pub(crate) mod antigravity;
