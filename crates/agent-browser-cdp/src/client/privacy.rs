//! Mechanical private transport window. This does not grant browser authority.
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub(super) struct PrivacyGate {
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
}

/// Client-bound transport permit; never an authority or serializable request.
pub struct PrivateWindow {
    gate: Arc<PrivacyGate>,
    session: String,
    deadline: Instant,
    finished: bool,
}

pub(super) struct CommandActivity {
    gate: Arc<PrivacyGate>,
    settled: bool,
    private: bool,
}

impl PrivacyGate {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State::default()),
        })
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
        if state.private || state.held || state.uncertain || state.raw_seen || state.ordinary != 0 {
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
        if state.private || state.held {
            return Err("cdp_private_window_held");
        }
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
            if state.public_fenced || state.held {
                return;
            }
            let Some(count) = state.ordinary.checked_add(1) else {
                state.held = true;
                return;
            };
            state.ordinary = count;
            CommandActivity {
                gate: self.clone(),
                settled: true,
                private: false,
            }
        };
        publish();
    }

    pub(super) fn public_observations_available(&self) -> bool {
        let state = self.lock();
        !state.public_fenced && !state.held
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
