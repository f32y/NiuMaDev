//! Pure sans-I/O push registration fingerprinting, retry scheduling, and per-host coordination.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use nmd_base::id::DeviceId;
#[cfg(feature = "schemars")]
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::protocol::{RemotePushEnvironment, RemotePushType, RemoteRelayHint};

pub const PUSH_RETRY_BASE_DELAY_MS: u64 = 3_000;
pub const PUSH_RETRY_MAX_DELAY_MS: u64 = 60_000;
pub const PUSH_MAX_AUTO_RETRIES: u32 = 4;

const FINGERPRINT_DOMAIN: &[u8] = b"nmd:push:registration:v1";

fn push_type_key(kind: RemotePushType) -> &'static str {
    match kind {
        RemotePushType::TurnFinished => "turn_finished",
        RemotePushType::TurnFailed => "turn_failed",
        RemotePushType::ApprovalNeeded => "approval_needed",
        RemotePushType::QuestionAsked => "question_asked",
        RemotePushType::ArtifactReviewNeeded => "artifact_review_needed",
    }
}

fn update_len_prefixed(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u32).to_be_bytes());
    hasher.update(bytes);
}

/// Computes a deterministic SHA-256 hex fingerprint for a host's push registration parameters.
///
/// Notification kinds are normalized into canonical `RemotePushType::ALL` order and deduplicated.
/// Relay URLs are trimmed and deduplicated while preserving preference order because candidate
/// priority affects push endpoint resolution.
pub fn compute_push_registration_fingerprint(
    token: &str,
    kinds: &[RemotePushType],
    environment: RemotePushEnvironment,
    relay_urls: &[String],
) -> String {
    let mut hasher = Sha256::new();
    update_len_prefixed(&mut hasher, FINGERPRINT_DOMAIN);
    update_len_prefixed(&mut hasher, environment.as_str().as_bytes());
    update_len_prefixed(&mut hasher, token.trim().as_bytes());

    let canonical_kinds: Vec<&str> = RemotePushType::ALL
        .into_iter()
        .filter(|candidate| kinds.contains(candidate))
        .map(push_type_key)
        .collect();
    hasher.update((canonical_kinds.len() as u32).to_be_bytes());

    for kind in canonical_kinds {
        update_len_prefixed(&mut hasher, kind.as_bytes());
    }

    let mut normalized_relays: Vec<&str> = Vec::with_capacity(relay_urls.len());

    for raw in relay_urls {
        let trimmed = raw.trim();

        if !trimmed.is_empty() && !normalized_relays.contains(&trimmed) {
            normalized_relays.push(trimmed);
        }
    }

    hasher.update((normalized_relays.len() as u32).to_be_bytes());

    for url in normalized_relays {
        update_len_prefixed(&mut hasher, url.as_bytes());
    }

    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);

    for byte in digest {
        let _ = write!(&mut hex, "{byte:02x}");
    }

    hex
}

/// Returns the exponential push registration retry delay in milliseconds (`3s << attempt`),
/// capped at `PUSH_RETRY_MAX_DELAY_MS`.
pub const fn push_retry_delay_ms(attempt: u32) -> u64 {
    if attempt >= 5 {
        return PUSH_RETRY_MAX_DELAY_MS;
    }

    let delay = PUSH_RETRY_BASE_DELAY_MS << attempt;

    if delay > PUSH_RETRY_MAX_DELAY_MS {
        PUSH_RETRY_MAX_DELAY_MS
    } else {
        delay
    }
}

/// Returns unique non-empty relay URLs in preference order for push endpoint discovery.
pub fn candidate_push_relay_urls(relay: Option<&RemoteRelayHint>) -> Vec<String> {
    relay
        .map(RemoteRelayHint::candidate_urls)
        .unwrap_or_default()
}

/// Serializable input passed to [`plan_push_registration`] from JSON bridges.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct PushRegistrationPlanInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desired_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_registered_fingerprint: Option<String>,
    pub is_online: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_retry_at_ms: Option<u64>,
    #[serde(default)]
    pub now_ms: u64,
}

impl PushRegistrationPlanInput {
    /// Evaluates this input with [`plan_push_registration`].
    pub fn evaluate(&self) -> PushRegistrationPlan {
        plan_push_registration(
            self.desired_fingerprint.as_deref(),
            self.last_registered_fingerprint.as_deref(),
            self.is_online,
            self.next_retry_at_ms,
            self.now_ms,
        )
    }
}

/// Action required to reconcile a host's push registration state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum PushRegistrationPlan {
    Register { fingerprint: String },
    Unregister,
    NoOp,
}

impl PushRegistrationPlan {
    /// Decides whether a host needs `Register`, `Unregister`, or `NoOp`.
    pub fn decide(
        desired_fingerprint: Option<&str>,
        last_registered_fingerprint: Option<&str>,
        is_online: bool,
        next_retry_at_ms: Option<u64>,
        now_ms: u64,
    ) -> Self {
        plan_push_registration(
            desired_fingerprint,
            last_registered_fingerprint,
            is_online,
            next_retry_at_ms,
            now_ms,
        )
    }
}

/// Pure planner deciding whether a host needs `Register`, `Unregister`, or `NoOp`.
pub fn plan_push_registration(
    desired_fingerprint: Option<&str>,
    last_registered_fingerprint: Option<&str>,
    is_online: bool,
    next_retry_at_ms: Option<u64>,
    now_ms: u64,
) -> PushRegistrationPlan {
    if !is_online {
        return PushRegistrationPlan::NoOp;
    }

    if next_retry_at_ms.is_some_and(|retry_at| now_ms < retry_at) {
        return PushRegistrationPlan::NoOp;
    }

    match (desired_fingerprint, last_registered_fingerprint) {
        (Some(desired), Some(registered)) if desired == registered => PushRegistrationPlan::NoOp,
        (Some(desired), _) => PushRegistrationPlan::Register {
            fingerprint: desired.to_string(),
        },
        (None, Some(_)) => PushRegistrationPlan::Unregister,
        (None, None) => PushRegistrationPlan::NoOp,
    }
}

/// Per-host push synchronization state maintained by [`PushRegistrationCoordinator`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct HostPushRegistrationState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_registered_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_flight: Option<PushRegistrationPlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_plan: Option<PushRegistrationPlan>,
    #[serde(default)]
    pub retry_attempt: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_retry_at_ms: Option<u64>,
    #[serde(default)]
    pub retries_exhausted: bool,
}

/// Stateful sans-I/O coordinator tracking per-host push sync status, in-flight deduplication,
/// and exponential retry backoff across mobile and web clients.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PushRegistrationCoordinator {
    hosts: BTreeMap<DeviceId, HostPushRegistrationState>,
}

impl PushRegistrationCoordinator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn host_state(&self, host_id: &DeviceId) -> Option<&HostPushRegistrationState> {
        self.hosts.get(host_id)
    }

    /// Evaluates the next push registration action for `host_id` at `now_ms`.
    pub fn plan_host(
        &self,
        host_id: &DeviceId,
        desired_fingerprint: Option<&str>,
        is_online: bool,
        now_ms: u64,
    ) -> PushRegistrationPlan {
        if !is_online {
            return PushRegistrationPlan::NoOp;
        }

        let state = self.hosts.get(host_id);
        let last_registered = state.and_then(|s| s.last_registered_fingerprint.as_deref());
        let raw_plan =
            plan_push_registration(desired_fingerprint, last_registered, true, None, now_ms);

        if raw_plan == PushRegistrationPlan::NoOp {
            return PushRegistrationPlan::NoOp;
        }

        let Some(state) = state else {
            return raw_plan;
        };

        if state.in_flight.as_ref() == Some(&raw_plan) {
            return PushRegistrationPlan::NoOp;
        }

        if state.failed_plan.as_ref() == Some(&raw_plan) {
            if state.retries_exhausted {
                return PushRegistrationPlan::NoOp;
            }

            return plan_push_registration(
                desired_fingerprint,
                last_registered,
                true,
                state.next_retry_at_ms,
                now_ms,
            );
        }

        raw_plan
    }

    /// Records that `plan` has been dispatched for `host_id`.
    pub fn mark_in_flight(&mut self, host_id: &DeviceId, plan: &PushRegistrationPlan) {
        if *plan == PushRegistrationPlan::NoOp {
            return;
        }

        let entry = self.hosts.entry(host_id.clone()).or_default();

        if entry.failed_plan.as_ref() != Some(plan) {
            entry.failed_plan = None;
            entry.retry_attempt = 0;
            entry.next_retry_at_ms = None;
            entry.retries_exhausted = false;
        }

        entry.in_flight = Some(plan.clone());
    }

    /// Commits a completed in-flight `plan`, returning `false` when superseded by a newer call.
    pub fn record_success(&mut self, host_id: &DeviceId, plan: &PushRegistrationPlan) -> bool {
        let Some(entry) = self.hosts.get_mut(host_id) else {
            return false;
        };

        if entry.in_flight.as_ref() != Some(plan) {
            return false;
        }

        entry.in_flight = None;
        entry.failed_plan = None;
        entry.retry_attempt = 0;
        entry.next_retry_at_ms = None;
        entry.retries_exhausted = false;

        match plan {
            PushRegistrationPlan::Register { fingerprint } => {
                entry.last_registered_fingerprint = Some(fingerprint.clone());
            }
            PushRegistrationPlan::Unregister => {
                entry.last_registered_fingerprint = None;
            }
            PushRegistrationPlan::NoOp => {}
        }

        true
    }

    /// Records a failed in-flight `plan` and returns the scheduled backoff delay in milliseconds,
    /// or `None` when the attempt was stale or automatic retries are exhausted.
    pub fn record_failure(
        &mut self,
        host_id: &DeviceId,
        plan: &PushRegistrationPlan,
        now_ms: u64,
    ) -> Option<u64> {
        let entry = self.hosts.get_mut(host_id)?;

        if entry.in_flight.as_ref() != Some(plan) {
            return None;
        }

        entry.in_flight = None;
        entry.failed_plan = Some(plan.clone());

        if entry.retry_attempt < PUSH_MAX_AUTO_RETRIES {
            let delay_ms = push_retry_delay_ms(entry.retry_attempt);
            entry.retry_attempt = entry.retry_attempt.saturating_add(1);
            entry.next_retry_at_ms = Some(now_ms.saturating_add(delay_ms));
            entry.retries_exhausted = false;
            Some(delay_ms)
        } else {
            entry.next_retry_at_ms = None;
            entry.retries_exhausted = true;
            None
        }
    }

    /// Clears cached sync state for an offline host so reconnecting always re-registers
    /// and recovers if the host dropped an expired push registration.
    pub fn on_host_offline(&mut self, host_id: &DeviceId) {
        self.hosts.remove(host_id);
    }

    /// Clears all host states when the client push token rotates.
    pub fn on_token_changed(&mut self) {
        self.hosts.clear();
    }

    /// Removes tracking state for a forgotten host.
    pub fn remove_host(&mut self, host_id: &DeviceId) {
        self.hosts.remove(host_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_is_deterministic_and_normalizes_kinds_and_relays() {
        let relays_a = vec![
            " https://relay-1.example ".to_string(),
            "https://relay-2.example".to_string(),
            "https://relay-1.example".to_string(),
            "".to_string(),
        ];

        let relays_b = vec![
            "https://relay-1.example".to_string(),
            "https://relay-2.example".to_string(),
        ];

        let fp_a = compute_push_registration_fingerprint(
            "  apns-token-123  ",
            &[
                RemotePushType::QuestionAsked,
                RemotePushType::TurnFinished,
                RemotePushType::QuestionAsked,
            ],
            RemotePushEnvironment::Production,
            &relays_a,
        );

        let fp_b = compute_push_registration_fingerprint(
            "apns-token-123",
            &[RemotePushType::TurnFinished, RemotePushType::QuestionAsked],
            RemotePushEnvironment::Production,
            &relays_b,
        );

        assert_eq!(fp_a.len(), 64);
        assert!(fp_a.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(fp_a, fp_b);

        // Changing environment, token, kinds, or relay order changes the fingerprint.
        let diff_env = compute_push_registration_fingerprint(
            "apns-token-123",
            &[RemotePushType::TurnFinished, RemotePushType::QuestionAsked],
            RemotePushEnvironment::Sandbox,
            &relays_b,
        );

        let diff_token = compute_push_registration_fingerprint(
            "apns-token-456",
            &[RemotePushType::TurnFinished, RemotePushType::QuestionAsked],
            RemotePushEnvironment::Production,
            &relays_b,
        );

        let diff_kinds = compute_push_registration_fingerprint(
            "apns-token-123",
            &[RemotePushType::TurnFinished],
            RemotePushEnvironment::Production,
            &relays_b,
        );

        let diff_relay_order = compute_push_registration_fingerprint(
            "apns-token-123",
            &[RemotePushType::TurnFinished, RemotePushType::QuestionAsked],
            RemotePushEnvironment::Production,
            &[
                "https://relay-2.example".to_string(),
                "https://relay-1.example".to_string(),
            ],
        );

        assert_ne!(fp_a, diff_env);
        assert_ne!(fp_a, diff_token);
        assert_ne!(fp_a, diff_kinds);
        assert_ne!(fp_a, diff_relay_order);
    }

    #[test]
    fn push_retry_delay_follows_3s_exponential_schedule_and_caps_cleanly() {
        assert_eq!(push_retry_delay_ms(0), 3_000);
        assert_eq!(push_retry_delay_ms(1), 6_000);
        assert_eq!(push_retry_delay_ms(2), 12_000);
        assert_eq!(push_retry_delay_ms(3), 24_000);
        assert_eq!(push_retry_delay_ms(4), 48_000);
        assert_eq!(push_retry_delay_ms(5), PUSH_RETRY_MAX_DELAY_MS);
        assert_eq!(push_retry_delay_ms(u32::MAX), PUSH_RETRY_MAX_DELAY_MS);
    }

    #[test]
    fn candidate_push_relay_urls_delegates_to_relay_hint_candidate_urls() {
        assert!(candidate_push_relay_urls(None).is_empty());

        let hint = RemoteRelayHint {
            url: " https://primary.example ".to_string(),
            access_key: "key".to_string(),
            fallback_urls: vec![
                "https://fallback.example".to_string(),
                "https://primary.example".to_string(),
                "   ".to_string(),
            ],
        };

        assert_eq!(
            candidate_push_relay_urls(Some(&hint)),
            vec!["https://primary.example", "https://fallback.example"]
        );
    }

    #[test]
    fn plan_push_registration_handles_register_unregister_backoff_and_offline() {
        // Offline host never triggers RPCs.
        assert_eq!(
            PushRegistrationPlan::decide(Some("fp1"), None, false, None, 1_000),
            PushRegistrationPlan::NoOp
        );
        assert_eq!(
            PushRegistrationPlan::decide(None, Some("fp1"), false, None, 1_000),
            PushRegistrationPlan::NoOp
        );

        // Active backoff suppresses retry until deadline.
        assert_eq!(
            PushRegistrationPlan::decide(Some("fp1"), None, true, Some(5_000), 4_999),
            PushRegistrationPlan::NoOp
        );
        assert_eq!(
            PushRegistrationPlan::decide(Some("fp1"), None, true, Some(5_000), 5_000),
            PushRegistrationPlan::Register {
                fingerprint: "fp1".to_string(),
            }
        );

        // Matching fingerprint is a no-op; changed fingerprint re-registers.
        assert_eq!(
            PushRegistrationPlan::decide(Some("fp1"), Some("fp1"), true, None, 5_000),
            PushRegistrationPlan::NoOp
        );
        assert_eq!(
            PushRegistrationPlan::decide(Some("fp2"), Some("fp1"), true, None, 5_000),
            PushRegistrationPlan::Register {
                fingerprint: "fp2".to_string(),
            }
        );

        // Clearing desired state unregisters only when previously registered.
        assert_eq!(
            PushRegistrationPlan::decide(None, Some("fp1"), true, None, 5_000),
            PushRegistrationPlan::Unregister
        );
        assert_eq!(
            PushRegistrationPlan::decide(None, None, true, None, 5_000),
            PushRegistrationPlan::NoOp
        );

        let input = PushRegistrationPlanInput {
            desired_fingerprint: Some("fp3".to_string()),
            last_registered_fingerprint: Some("fp1".to_string()),
            is_online: true,
            next_retry_at_ms: Some(4_000),
            now_ms: 5_000,
        };

        assert_eq!(
            input.evaluate(),
            PushRegistrationPlan::Register {
                fingerprint: "fp3".to_string(),
            }
        );
    }

    #[test]
    fn coordinator_tracks_in_flight_backoff_exhaustion_and_resets() {
        let mut coordinator = PushRegistrationCoordinator::new();
        let host = DeviceId::from("0123456789abcdef");

        let plan1 = coordinator.plan_host(&host, Some("fp1"), true, 1_000);

        assert_eq!(
            plan1,
            PushRegistrationPlan::Register {
                fingerprint: "fp1".to_string(),
            }
        );

        coordinator.mark_in_flight(&host, &plan1);
        assert_eq!(
            coordinator.plan_host(&host, Some("fp1"), true, 1_000),
            PushRegistrationPlan::NoOp
        );

        // Four consecutive failures follow 3s, 6s, 12s, 24s backoff, then stop retrying.
        let mut now = 1_000u64;
        let expected_delays = [3_000, 6_000, 12_000, 24_000];

        for expected in expected_delays {
            let delay = coordinator.record_failure(&host, &plan1, now);
            assert_eq!(delay, Some(expected));
            assert_eq!(
                coordinator.plan_host(&host, Some("fp1"), true, now + expected - 1),
                PushRegistrationPlan::NoOp
            );

            now += expected;
            let retry_plan = coordinator.plan_host(&host, Some("fp1"), true, now);
            assert_eq!(retry_plan, plan1);
            coordinator.mark_in_flight(&host, &retry_plan);
        }

        // Fifth failure exhausts auto-retries for the same fingerprint.
        assert_eq!(coordinator.record_failure(&host, &plan1, now), None);
        assert_eq!(
            coordinator.plan_host(&host, Some("fp1"), true, now + 100_000),
            PushRegistrationPlan::NoOp
        );

        // A new desired fingerprint bypasses the stale exhaustion immediately.
        let plan2 = coordinator.plan_host(&host, Some("fp2"), true, now + 100_000);

        assert_eq!(
            plan2,
            PushRegistrationPlan::Register {
                fingerprint: "fp2".to_string(),
            }
        );

        coordinator.mark_in_flight(&host, &plan2);
        assert!(!coordinator.record_success(&host, &plan1));
        assert!(coordinator.record_success(&host, &plan2));
        assert_eq!(
            coordinator.plan_host(&host, Some("fp2"), true, now + 100_000),
            PushRegistrationPlan::NoOp
        );

        // Disabling push triggers Unregister; success clears last registered fingerprint.
        let unregister = coordinator.plan_host(&host, None, true, now + 100_000);
        assert_eq!(unregister, PushRegistrationPlan::Unregister);
        coordinator.mark_in_flight(&host, &unregister);
        assert!(coordinator.record_success(&host, &unregister));
        assert_eq!(
            coordinator.plan_host(&host, None, true, now + 100_000),
            PushRegistrationPlan::NoOp
        );

        // Going offline clears state so reconnecting re-registers cleanly.
        let reconnect_plan = coordinator.plan_host(&host, Some("fp2"), true, now + 100_000);
        coordinator.mark_in_flight(&host, &reconnect_plan);
        assert!(coordinator.record_success(&host, &reconnect_plan));
        coordinator.on_host_offline(&host);

        assert_eq!(
            coordinator.plan_host(&host, Some("fp2"), true, now + 100_000),
            PushRegistrationPlan::Register {
                fingerprint: "fp2".to_string(),
            }
        );

        // Token rotation clears all hosts.
        coordinator.mark_in_flight(&host, &reconnect_plan);
        assert!(coordinator.record_success(&host, &reconnect_plan));
        coordinator.on_token_changed();
        assert!(coordinator.host_state(&host).is_none());
    }
}
