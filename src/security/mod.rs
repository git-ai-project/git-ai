//! TrackAI Endpoint security-v2 record shipping.

pub mod activation;
pub mod claude_decisions;
pub mod codex_decisions;
pub mod day_one_scan;
pub mod delivery;
pub mod delivery_queue;
pub mod health;
pub mod inventory;
pub mod lease_state;
pub mod person_decisions;
pub mod policy_apply;
pub mod records;
pub mod shipper;
pub mod tail;

/// Retained only for the legacy daemon control response. Task6 evaluation is
/// retired; production remains off until Task20g supplies a lease context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorMode {
    Off,
}
