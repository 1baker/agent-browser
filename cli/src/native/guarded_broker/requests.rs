//! Attachment-local request accounting. This is not a custody/authority grant.
//! Reserve before fallible work; unknown effects keep the attachment held.
use super::protocol::{Binding, Request};
use std::collections::{BTreeSet, VecDeque};

const LIMIT: usize = 4096;

pub(super) struct Requests {
    binding: Binding,
    durable: BTreeSet<String>,
    passive: BTreeSet<String>,
    passive_order: VecDeque<String>,
    in_flight: BTreeSet<String>,
    uncertain: BTreeSet<String>,
    control_active: bool,
    detached: bool,
}

impl Requests {
    /// Only the retained attachment creator may construct this accounting.
    /// Binding equality here does not establish that creator's native witness.
    pub(super) fn new(binding: Binding) -> Self {
        Self {
            binding,
            durable: BTreeSet::new(),
            passive: BTreeSet::new(),
            passive_order: VecDeque::new(),
            in_flight: BTreeSet::new(),
            uncertain: BTreeSet::new(),
            control_active: false,
            detached: false,
        }
    }

    pub(super) fn reserve(&mut self, request: &Request) -> Result<(), &'static str> {
        request.require_binding(&self.binding)?;
        let id = request.identity().0;
        if self.durable.contains(id) || self.passive.contains(id) {
            return Err("broker_request_not_replayable");
        }
        if matches!(request, Request::Detach { .. }) {
            if self.control_active || !self.in_flight.is_empty() || !self.uncertain.is_empty() {
                return Err("broker_detach_effects_unsettled");
            }
            // Cleanup remains possible after the command ceiling. Repeated
            // cleanup may prove detachment, never reopen a browser or command.
            if !self.detached {
                self.durable.insert(id.to_owned());
                self.detached = true;
            }
            return Ok(());
        }
        if self.detached {
            return Err("broker_attachment_detached");
        }
        match request {
            Request::Events { .. } => {
                self.passive.insert(id.to_owned());
                self.passive_order.push_back(id.to_owned());
                if self.passive_order.len() > LIMIT {
                    if let Some(old) = self.passive_order.pop_front() {
                        self.passive.remove(&old);
                    }
                }
            }
            Request::Command { .. } => {
                if self.durable.len() >= LIMIT {
                    return Err("broker_request_limit");
                }
                self.durable.insert(id.to_owned());
                self.in_flight.insert(id.to_owned());
            }
            Request::Detach { .. } => unreachable!(),
        }
        Ok(())
    }

    pub(super) fn finish(&mut self, id: &str, outcome_known: bool) -> Result<(), &'static str> {
        if !self.in_flight.remove(id) {
            return Err("broker_request_not_in_flight");
        }
        if !outcome_known {
            self.uncertain.insert(id.to_owned());
        }
        // The durable reservation survives success, refusal and unknown.
        Ok(())
    }

    pub(super) fn is_detached(&self) -> bool {
        self.detached
    }

    /// A fresh authority may unblock an outstanding command's dialog, but it
    /// cannot revive an uncertain attachment or race its final detachment.
    pub(super) fn begin_control(&mut self) -> Result<(), &'static str> {
        if self.detached || !self.uncertain.is_empty() {
            return Err("broker_control_attachment_not_current");
        }
        if self.control_active {
            return Err("broker_control_already_pending");
        }
        self.control_active = true;
        Ok(())
    }

    pub(super) fn finish_control(&mut self) {
        self.control_active = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::guarded_broker::protocol::TaskContext;
    use serde_json::json;

    fn binding() -> Binding {
        Binding {
            attachment_id: "a".into(),
            browser_id: "b".into(),
            profile_id: "p".into(),
            session_name: "s".into(),
            target_id: "t".into(),
            generation: "g".into(),
        }
    }

    fn command(id: &str) -> Request {
        Request::Command {
            request_id: id.into(),
            binding: binding(),
            method: "Runtime.evaluate".into(),
            params: json!({}),
            task_context: TaskContext {
                task_authority: json!({"synthetic":true}),
                task_step_id: "step".into(),
                task_evidence_bytes: 1,
                task_name: "task".into(),
                service_name: "service".into(),
                agent_name: "agent".into(),
            },
        }
    }

    fn detach(id: &str) -> Request {
        Request::Detach {
            request_id: id.into(),
            binding: binding(),
        }
    }

    #[test]
    fn native_broker_requests_keep_consumed_identity_after_known_or_unknown_outcome() {
        for known in [false, true] {
            let mut requests = Requests::new(binding());
            requests.reserve(&command("original")).unwrap();
            assert!(requests.reserve(&command("original")).is_err());
            requests.finish("original", known).unwrap();
            assert!(requests.reserve(&command("original")).is_err());
            assert_eq!(requests.reserve(&detach("cleanup")).is_ok(), known);
        }
    }

    #[test]
    fn native_broker_requests_poll_independently_and_refuse_detach_while_command_pending() {
        let mut requests = Requests::new(binding());
        requests.reserve(&command("evaluation")).unwrap();
        requests
            .reserve(&Request::Events {
                request_id: "events".into(),
                binding: binding(),
                cursor: 0,
            })
            .unwrap();
        assert_eq!(
            requests.reserve(&detach("cleanup")),
            Err("broker_detach_effects_unsettled")
        );
        requests.finish("evaluation", true).unwrap();
        requests.reserve(&detach("cleanup")).unwrap();
        requests.reserve(&detach("cleanup-proof")).unwrap();
        assert_eq!(requests.durable.len(), 2);
        assert!(requests.reserve(&command("later-command")).is_err());
    }

    #[test]
    fn native_broker_requests_passive_window_cannot_evict_durable_command_identity() {
        let mut requests = Requests::new(binding());
        requests.reserve(&command("original")).unwrap();
        requests.finish("original", true).unwrap();
        for index in 0..=LIMIT {
            requests
                .reserve(&Request::Events {
                    request_id: format!("event-{index}"),
                    binding: binding(),
                    cursor: 0,
                })
                .unwrap();
        }
        assert!(requests.reserve(&command("original")).is_err());
        assert_eq!(requests.passive.len(), LIMIT);
        assert_eq!(requests.passive_order.len(), LIMIT);
    }

    #[test]
    fn native_broker_requests_reject_foreign_binding_without_consuming_original_id() {
        let mut requests = Requests::new(binding());
        let mut foreign = binding();
        foreign.generation = "different".into();
        assert!(requests
            .reserve(&Request::Detach {
                request_id: "original".into(),
                binding: foreign
            })
            .is_err());
        requests.reserve(&command("original")).unwrap();
    }

    #[test]
    fn native_broker_requests_control_can_unblock_a_command_but_fences_detachment() {
        let mut requests = Requests::new(binding());
        requests.reserve(&command("evaluation")).unwrap();
        requests.begin_control().unwrap();
        assert_eq!(
            requests.begin_control(),
            Err("broker_control_already_pending")
        );
        requests.finish("evaluation", true).unwrap();
        assert_eq!(
            requests.reserve(&detach("cleanup")),
            Err("broker_detach_effects_unsettled")
        );
        requests.finish_control();
        requests.reserve(&detach("cleanup")).unwrap();
        assert!(requests.is_detached());
        assert!(requests.begin_control().is_err());
    }

    #[test]
    fn native_broker_requests_unknown_command_cannot_gain_fresh_control() {
        let mut requests = Requests::new(binding());
        requests.reserve(&command("original")).unwrap();
        requests.finish("original", false).unwrap();
        assert_eq!(
            requests.begin_control(),
            Err("broker_control_attachment_not_current")
        );
        assert!(requests.reserve(&detach("cleanup")).is_err());
        assert!(requests.reserve(&command("original")).is_err());
    }
}
