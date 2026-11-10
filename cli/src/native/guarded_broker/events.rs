//! Bounded page-session events from the original client's independent receiver.
use agent_browser_cdp::types::CdpEvent;
use serde_json::{json, Value};
use std::collections::VecDeque;
use tokio::sync::broadcast;

const BATCH_COUNT: usize = 256;
const BATCH_BYTES: usize = 786_432;
const BUFFER_COUNT: usize = 4096;
const BUFFER_BYTES: usize = 16_777_216;

pub(super) struct Events {
    receiver: broadcast::Receiver<CdpEvent>,
    page: String,
    next: u64,
    events: VecDeque<(Value, usize)>,
    bytes: usize,
    overflow: bool,
    acknowledged: u64,
}

impl Events {
    pub(super) fn new(receiver: broadcast::Receiver<CdpEvent>, page: String) -> Self {
        Self {
            receiver,
            page,
            next: 0,
            events: VecDeque::new(),
            bytes: 0,
            overflow: false,
            acknowledged: 0,
        }
    }

    pub(super) fn poll(&mut self, cursor: u64) -> Result<Value, String> {
        if cursor > self.next || cursor < self.acknowledged {
            return Err("broker_event_cursor_invalid".into());
        }
        self.acknowledged = cursor;
        while self.events.front().is_some_and(|(event, _)| {
            event["sequence"]
                .as_u64()
                .is_some_and(|sequence| sequence <= cursor)
        }) {
            self.bytes -= self.events.pop_front().expect("checked front").1;
        }
        for _ in 0..BUFFER_COUNT {
            match self.receiver.try_recv() {
                Ok(event) => {
                    if event.session_id.as_deref() != Some(&self.page) || !allowed(&event.method) {
                        continue;
                    }
                    self.next = self
                        .next
                        .checked_add(1)
                        .ok_or("broker_event_sequence_exhausted")?;
                    let value =
                        json!({"sequence":self.next, "method":event.method, "params":event.params});
                    let bytes = serde_json::to_vec(&value)
                        .map_err(|_| "broker_event_encoding_failed")?
                        .len();
                    if bytes > BATCH_BYTES {
                        self.overflow = true;
                        continue;
                    }
                    self.events.push_back((value, bytes));
                    self.bytes += bytes;
                    while self.events.len() > BUFFER_COUNT || self.bytes > BUFFER_BYTES {
                        self.bytes -= self
                            .events
                            .pop_front()
                            .ok_or("broker_event_buffer_invalid")?
                            .1;
                        self.overflow = true;
                    }
                }
                Err(broadcast::error::TryRecvError::Empty) => break,
                Err(broadcast::error::TryRecvError::Lagged(_)) => {
                    self.overflow = true;
                }
                Err(broadcast::error::TryRecvError::Closed) => {
                    return Err("broker_event_source_closed".into())
                }
            }
        }
        if self.overflow {
            return Ok(json!({"cursor":self.next,"overflow":true,"events":[]}));
        }
        let mut batch = Vec::new();
        let mut bytes = 0;
        for (event, length) in &self.events {
            if batch.len() == BATCH_COUNT || bytes + length > BATCH_BYTES {
                break;
            }
            batch.push(event.clone());
            bytes += length;
        }
        let cursor = batch
            .last()
            .and_then(|event| event["sequence"].as_u64())
            .unwrap_or(cursor);
        Ok(json!({"cursor":cursor,"overflow":false,"events":batch}))
    }
}

fn allowed(method: &str) -> bool {
    matches!(
        method,
        "Page.javascriptDialogOpening"
            | "Page.javascriptDialogClosed"
            | "Page.loadEventFired"
            | "Page.domContentEventFired"
            | "Page.frameNavigated"
            | "Page.frameDetached"
            | "Network.responseReceived"
            | "Network.loadingFinished"
            | "Network.loadingFailed"
            | "Network.requestWillBeSent"
            | "Runtime.executionContextCreated"
            | "Runtime.executionContextDestroyed"
            | "Runtime.executionContextsCleared"
            | "Runtime.consoleAPICalled"
            | "Runtime.exceptionThrown"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    fn event(page: &str, method: &str, params: Value) -> CdpEvent {
        CdpEvent {
            method: method.into(),
            params,
            session_id: Some(page.into()),
        }
    }
    #[test]
    fn native_broker_events_are_page_bound_and_cursor_checked() {
        let (sender, receiver) = broadcast::channel(512);
        let mut events = Events::new(receiver, "original-page".into());
        sender
            .send(event("foreign", "Page.frameNavigated", json!({})))
            .unwrap();
        sender
            .send(event("original-page", "Target.targetCreated", json!({})))
            .unwrap();
        sender
            .send(event(
                "original-page",
                "Page.frameNavigated",
                json!({"frame":{"url":"https://example.test/"}}),
            ))
            .unwrap();
        let first = events.poll(0).unwrap();
        assert_eq!(first["events"].as_array().unwrap().len(), 1);
        assert_eq!(first["cursor"], 1);
        assert!(events.poll(2).is_err());
        assert!(events.poll(1).unwrap()["events"]
            .as_array()
            .unwrap()
            .is_empty());
        assert!(events.poll(0).is_err());
    }
    #[test]
    fn native_broker_events_lag_and_oversize_are_holds_never_continuity() {
        let (sender, receiver) = broadcast::channel(2);
        let mut events = Events::new(receiver, "page".into());
        for _ in 0..8 {
            sender
                .send(event("page", "Page.loadEventFired", json!({})))
                .unwrap();
        }
        assert_eq!(events.poll(0).unwrap()["overflow"], true);
        let (sender, receiver) = broadcast::channel(2);
        let mut events = Events::new(receiver, "page".into());
        sender
            .send(event(
                "page",
                "Page.loadEventFired",
                json!({"oversize":"x".repeat(BATCH_BYTES)}),
            ))
            .unwrap();
        assert_eq!(events.poll(0).unwrap()["overflow"], true);
        drop(sender);
        assert!(events.poll(0).is_err());
    }
}
