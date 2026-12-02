//! Mechanical private transport window. This does not grant browser authority.
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Restrict-only Native owner hook, never task authority or a caller JSON flag.
/// The returned lease stays held through the complete ordinary activity.
pub trait DurableRestriction: Send + Sync {
    fn command(&self) -> Result<Box<dyn Send>, &'static str>;
    fn projection(&self) -> Result<Box<dyn Send>, &'static str>;
    fn relay_scope(&self) -> Option<(&str, (u64, u64))> {
        None
    }
}

pub(super) struct PrivacyGate {
    restriction: Option<Arc<dyn DurableRestriction>>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    ordinary: usize,
    private: bool,
    held: bool,
    uncertain: bool,
    public_fenced: bool,
    raw_seen: bool,
    private_busy: bool,
    reconnecting: bool,
}

/// Client-bound transport permit; never an authority or serializable request.
pub struct PrivateWindow {
    gate: Arc<PrivacyGate>,
    session: String,
    deadline: Instant,
    finished: bool,
}

/// One in-process replacement reservation. Dropping it never clears owner HOLD.
pub(super) struct ReconnectReservation {
    gate: Arc<PrivacyGate>,
    committed: bool,
    _restriction: Option<Box<dyn Send>>,
}

pub(super) struct CommandActivity {
    gate: Arc<PrivacyGate>,
    settled: bool,
    private: bool,
    _restriction: Option<Box<dyn Send>>,
}

impl PrivacyGate {
    pub(super) fn relay_scope(&self) -> Option<(&str, (u64, u64))> {
        self.restriction.as_ref()?.relay_scope()
    }

    pub(super) fn new() -> Arc<Self> {
        Self::with_restriction(None)
    }

    pub(super) fn with_restriction(restriction: Option<Arc<dyn DurableRestriction>>) -> Arc<Self> {
        Arc::new(Self {
            restriction,
            state: Mutex::new(State::default()),
        })
    }

    pub(super) fn pending_replacement(
        restriction: Option<Arc<dyn DurableRestriction>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            restriction,
            state: Mutex::new(State {
                reconnecting: true,
                ..State::default()
            }),
        })
    }

    pub(super) fn reserve_reconnect(
        self: &Arc<Self>,
    ) -> Result<ReconnectReservation, &'static str> {
        let mut state = self.lock();
        if state.private
            || state.held
            || state.uncertain
            || state.public_fenced
            || state.raw_seen
            || state.ordinary != 0
            || state.private_busy
            || state.reconnecting
        {
            return Err("cdp_private_reconnect_unavailable");
        }
        let restriction = self.command_restriction()?;
        state.reconnecting = true;
        Ok(ReconnectReservation {
            gate: self.clone(),
            committed: false,
            _restriction: restriction,
        })
    }

    pub(super) fn restriction(&self) -> Option<Arc<dyn DurableRestriction>> {
        self.restriction.clone()
    }

    fn command_restriction(&self) -> Result<Option<Box<dyn Send>>, &'static str> {
        self.restriction.as_ref().map(|r| r.command()).transpose()
    }
    fn projection_restriction(&self) -> Result<Option<Box<dyn Send>>, &'static str> {
        self.restriction
            .as_ref()
            .map(|r| r.projection())
            .transpose()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => {
                let mut state = poisoned.into_inner();
                state.held = true;
                state
            }
        }
    }

    pub(super) fn begin(
        self: &Arc<Self>,
        session: &str,
        deadline: Instant,
    ) -> Result<PrivateWindow, &'static str> {
        let mut state = self.lock();
        if session.is_empty()
            || session.len() > 4096
            || session.contains('\0')
            || deadline <= Instant::now()
        {
            return Err("cdp_private_window_invalid");
        }
        if state.private
            || state.held
            || state.uncertain
            || state.raw_seen
            || state.ordinary != 0
            || state.reconnecting
        {
            return Err("cdp_private_window_unavailable");
        }
        state.private = true;
        state.public_fenced = true;
        Ok(PrivateWindow {
            gate: self.clone(),
            session: session.to_owned(),
            deadline,
            finished: false,
        })
    }

    pub(super) fn ordinary(self: &Arc<Self>, raw: bool) -> Result<CommandActivity, &'static str> {
        let mut state = self.lock();
        if state.private || state.held || state.reconnecting {
            return Err("cdp_private_window_held");
        }
        let restriction = self.command_restriction()?;
        // Raw inspect commands have no tracked response or cancellation proof.
        // Preserve their ordinary behavior, but never call them quiescent.
        state.raw_seen |= raw;
        state.ordinary = state
            .ordinary
            .checked_add(1)
            .ok_or("cdp_command_capacity_exhausted")?;
        Ok(CommandActivity {
            gate: self.clone(),
            settled: false,
            private: false,
            _restriction: restriction,
        })
    }

    pub(super) fn private(
        self: &Arc<Self>,
        window: &PrivateWindow,
    ) -> Result<CommandActivity, &'static str> {
        self.check(window)?;
        let mut state = self.lock();
        if state.held || !state.private || state.private_busy || Instant::now() >= window.deadline {
            return Err("cdp_private_window_unavailable");
        }
        state.private_busy = true;
        Ok(CommandActivity {
            gate: self.clone(),
            settled: false,
            private: true,
            _restriction: None,
        })
    }

    pub(super) fn check(&self, window: &PrivateWindow) -> Result<Duration, &'static str> {
        if !std::ptr::eq(self, Arc::as_ptr(&window.gate)) {
            return Err("cdp_private_window_foreign_client");
        }
        let mut state = self.lock();
        if !state.private || state.held || window.finished {
            return Err("cdp_private_window_held");
        }
        match window.deadline.checked_duration_since(Instant::now()) {
            Some(remaining) if !remaining.is_zero() => Ok(remaining),
            _ => {
                state.held = true;
                Err("cdp_private_window_expired")
            }
        }
    }

    pub(super) fn hold(&self) {
        self.lock().held = true;
    }

    pub(super) fn publish(self: &Arc<Self>, publish: impl FnOnce()) {
        // Reserve under begin()'s lock, then publish outside it: a blocked
        // observer/debug sink must refuse private entry, not stall its lock.
        let _activity = {
            let mut state = self.lock();
            if state.public_fenced || state.held || state.reconnecting {
                return;
            }
            let Ok(restriction) = self.projection_restriction() else {
                return;
            };
            let Some(count) = state.ordinary.checked_add(1) else {
                state.held = true;
                return;
            };
            state.ordinary = count;
            CommandActivity {
                gate: self.clone(),
                settled: true,
                private: false,
                _restriction: restriction,
            }
        };
        publish();
    }

    pub(super) fn projection(self: &Arc<Self>) -> Result<CommandActivity, &'static str> {
        let mut state = self.lock();
        if state.public_fenced || state.held || state.reconnecting {
            return Err("cdp_private_projection_held");
        }
        let restriction = self.projection_restriction()?;
        state.ordinary = state
            .ordinary
            .checked_add(1)
            .ok_or("cdp_command_capacity_exhausted")?;
        Ok(CommandActivity {
            gate: self.clone(),
            settled: true,
            private: false,
            _restriction: restriction,
        })
    }

    pub(super) fn public_observations_available(&self) -> bool {
        let state = self.lock();
        !state.public_fenced
            && !state.held
            && !state.reconnecting
            && self.projection_restriction().is_ok()
    }
}

impl ReconnectReservation {
    pub(super) fn commit(mut self, replacement: &Arc<PrivacyGate>) -> Result<(), &'static str> {
        if Arc::ptr_eq(&self.gate, replacement) {
            return Err("cdp_private_reconnect_unavailable");
        }
        // The old gate always precedes the unpublished new gate. No await or
        // callback occurs while committing retirement and enabling its successor.
        let mut old = self.gate.lock();
        let mut new = replacement.lock();
        if !old.reconnecting
            || old.private
            || old.held
            || old.uncertain
            || old.public_fenced
            || old.raw_seen
            || old.ordinary != 0
            || old.private_busy
            || !new.reconnecting
            || new.private
            || new.held
            || new.uncertain
            || new.public_fenced
            || new.raw_seen
            || new.ordinary != 0
        {
            return Err("cdp_private_reconnect_unavailable");
        }
        old.held = true;
        old.reconnecting = false;
        new.reconnecting = false;
        self.committed = true;
        Ok(())
    }
}

impl Drop for ReconnectReservation {
    fn drop(&mut self) {
        if !self.committed {
            // Only this reservation is released; concurrent HOLD remains sticky.
            self.gate.lock().reconnecting = false;
        }
    }
}

impl CommandActivity {
    pub(super) fn settle(&mut self) {
        self.settled = true;
    }
}

impl Drop for CommandActivity {
    fn drop(&mut self) {
        let mut state = self.gate.lock();
        if self.private {
            state.private_busy = false;
            state.held |= !self.settled;
            return;
        }
        if let Some(remaining) = state.ordinary.checked_sub(1) {
            state.ordinary = remaining;
        } else {
            state.held = true;
        }
        state.uncertain |= !self.settled;
    }
}

impl Drop for PrivateWindow {
    fn drop(&mut self) {
        if !self.finished {
            self.gate.hold();
        }
    }
}

impl PrivateWindow {
    pub(super) fn session(&self) -> &str {
        &self.session
    }
    pub(super) fn deadline(&self) -> Instant {
        self.deadline
    }

    /// End the mechanical command exclusion after the Native owner has proved
    /// its fields safe. Public event/raw projection intentionally stays fenced.
    pub fn complete(mut self) -> Result<(), String> {
        self.gate.check(&self).map_err(str::to_owned)?;
        {
            let mut state = self.gate.lock();
            if state.held || state.private_busy || Instant::now() >= self.deadline {
                return Err("cdp_private_window_held".into());
            }
            state.private = false;
        }
        self.finished = true;
        Ok(())
    }
}

#[cfg(test)]
mod reconnect_tests {
    use super::*;

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(60)
    }

    #[test]
    fn queued_projection_guard_excludes_private_entry_through_consumer_lifetime() {
        let gate = PrivacyGate::new();
        let queued_send = gate.projection().unwrap();
        assert!(gate.begin("PUBLIC-page", deadline()).is_err());
        drop(queued_send);
        let private = gate.begin("PUBLIC-page", deadline()).unwrap();
        assert!(gate.projection().is_err());
        private.complete().unwrap();
        assert!(gate.ordinary(false).is_ok());
        assert!(gate.projection().is_err());
    }

    #[test]
    fn reservation_serializes_private_entry_ordinary_work_and_publication() {
        let gate = PrivacyGate::new();
        let reservation = gate.reserve_reconnect().unwrap();
        assert!(gate.begin("PUBLIC-page", deadline()).is_err());
        assert!(gate.ordinary(false).is_err());
        assert!(gate.reserve_reconnect().is_err());
        assert!(!gate.public_observations_available());
        gate.publish(|| panic!("pending publication must remain suppressed"));
        drop(reservation);
        assert!(gate.public_observations_available());
        assert!(gate.begin("PUBLIC-page", deadline()).is_ok());
    }

    #[test]
    fn active_completed_and_abandoned_private_lifetimes_cannot_reconnect() {
        for mode in 0..3 {
            let gate = PrivacyGate::new();
            let window = gate.begin("PUBLIC-page", deadline()).unwrap();
            if mode == 0 {
                assert!(gate.reserve_reconnect().is_err());
            }
            if mode == 1 {
                window.complete().unwrap();
            } else {
                drop(window);
            }
            assert!(gate.reserve_reconnect().is_err());
        }
    }

    #[test]
    fn late_hold_refuses_commit_and_remains_after_reservation_drop() {
        let old = PrivacyGate::new();
        let reservation = old.reserve_reconnect().unwrap();
        let new = PrivacyGate::pending_replacement(None);
        old.hold();
        assert_eq!(
            reservation.commit(&new),
            Err("cdp_private_reconnect_unavailable")
        );
        assert!(old.begin("PUBLIC-page", deadline()).is_err());
        assert!(old.ordinary(false).is_err());
        assert!(!old.public_observations_available());
        assert!(!new.public_observations_available());
    }

    #[test]
    fn clean_commit_retires_old_gate_and_enables_only_distinct_successor() {
        let old = PrivacyGate::new();
        let reservation = old.reserve_reconnect().unwrap();
        let new = PrivacyGate::pending_replacement(None);
        new.publish(|| panic!("unpublished new client cannot emit events"));
        assert!(new.ordinary(false).is_err());
        reservation.commit(&new).unwrap();
        assert!(!old.public_observations_available());
        assert!(old.ordinary(false).is_err());
        assert!(old.begin("PUBLIC-page", deadline()).is_err());
        assert!(old.reserve_reconnect().is_err());
        let window = new.begin("PUBLIC-page", deadline()).unwrap();
        assert_eq!(old.check(&window), Err("cdp_private_window_foreign_client"));
        window.complete().unwrap();
    }

    #[test]
    fn incomplete_ordinary_and_untracked_raw_work_cannot_be_reset() {
        let old = PrivacyGate::new();
        let activity = old.ordinary(false).unwrap();
        assert!(old.reserve_reconnect().is_err());
        drop(activity);
        assert!(old.reserve_reconnect().is_err());
        let raw = PrivacyGate::new();
        let mut activity = raw.ordinary(true).unwrap();
        activity.settle();
        drop(activity);
        assert!(raw.reserve_reconnect().is_err());
    }

    #[test]
    fn reservation_cancel_does_not_clear_concurrent_hold_or_poison() {
        let gate = PrivacyGate::new();
        let reservation = gate.reserve_reconnect().unwrap();
        // This deliberate panic touches only the known mutex, not the Native
        // callback trait object; no AssertUnwindSafe blanket is needed.
        let state = &gate.state;
        let _ = std::panic::catch_unwind(|| {
            let _lock = state.lock().unwrap();
            panic!("PUBLIC-poison");
        });
        drop(reservation);
        assert!(gate.ordinary(false).is_err());
        assert!(gate.reserve_reconnect().is_err());
    }
}
