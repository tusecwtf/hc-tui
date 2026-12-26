//! Down parking: attach open failures and mid-stream ends park the
//! spec in `Down` with bounded backoff — or `Gone` when the wire can
//! never work — never a hot retry loop.
use super::*;

/// A live attach must survive this long before a later disconnect resets
/// retry backoff back to `RETRY_MIN`.
pub(super) const STABLE_CONNECTION_PERIOD: Duration = Duration::from_secs(45);

fn jitter_delay(base: Duration, attempts: u32) -> Duration {
    let nanos = base.as_nanos() as u64;
    if nanos == 0 {
        return base;
    }
    let clock = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let mix = clock
        .wrapping_add(u64::from(attempts).wrapping_mul(0x9e37_79b9))
        .wrapping_mul(0x517c_c1b7_2722_0a95);
    let factor = 80 + ((mix >> 32) % 41);
    Duration::from_nanos(nanos.saturating_mul(factor) / 100)
}

pub(super) fn next_backoff_attempts(live: &Live, now: Instant) -> u32 {
    if now.duration_since(live.live_since) >= STABLE_CONNECTION_PERIOD {
        0
    } else {
        live.prior_attempts
    }
}

impl Pane {
    /// The open failed: bounded backoff (carrying prior attempts) before
    /// the next try. An `unsupported` answer means the core cannot
    /// attach at all — the pane parks Gone with the reason visible
    /// instead of retrying forever; the inventory view reconciles it.
    pub(super) fn on_failed(&mut self, why: String, unsupported: bool, now: Instant) {
        let State::Opening { spec, attempts, .. } = &self.state else {
            return;
        };
        let (spec, attempts) = (spec.clone(), *attempts);
        self.state = State::Idle;
        self.wire_lost();
        if unsupported {
            self.state = State::Gone {
                spec,
                reason: why,
                permanent: true,
            };
        } else {
            self.arm_down(spec, why, attempts, now);
        }
    }

    /// The wire ended mid-stream: the next retry reattaches with
    /// `resumed` so recovery doesn't stamp fresh size-ownership
    /// activity. Owned tasks are aborted so nothing outlives the pane.
    pub(super) fn on_ended(&mut self, now: Instant) {
        let State::Live(live) = &self.state else {
            return; // already Down/Gone — keep the recorded reason
        };
        let spec = live.spec.clone();
        let next_attempts = next_backoff_attempts(live, now);
        leave_live(live);
        self.arm_down(spec, "the attach stream ended".into(), next_attempts, now);
    }

    /// Parks `spec` in `Down` with exponential backoff and ±20% jitter.
    /// Off-tab remote `Standby` panes defer recovery until revisited so a
    /// transport drop cannot trigger a `64 × history` reconnect storm.
    pub(super) fn arm_down(&mut self, spec: Spec, reason: String, attempts: u32, now: Instant) {
        let size_owned = matches!(&self.state, State::Live(live) if live.size_owned)
            || (self.owned_incarnation.is_some() && self.owned_incarnation == self.incarnation);
        if matches!(self.state, State::Live(_)) {
            self.discard_pending_incarnation();
        }
        // The wire is gone: it may have missed bytes, so its VT is no
        // longer current and no attach may continue it.
        self.wire_lost();
        if !size_owned && self.pacing.off_tab && self.pacing.remote && spec.role == Role::Standby {
            self.lazy_suspended = true;
            self.state = State::Down {
                spec,
                reason,
                retry_at: now + Duration::from_secs(3600 * 24 * 365),
                attempts: attempts.saturating_add(1),
            };
            return;
        }
        let base = RETRY_MIN
            .saturating_mul(1u32 << attempts.min(10))
            .min(RETRY_MAX);
        let delay = jitter_delay(base, attempts).min(RETRY_MAX);
        self.state = State::Down {
            spec,
            reason,
            retry_at: now + delay,
            attempts: attempts.saturating_add(1),
        };
    }
}
