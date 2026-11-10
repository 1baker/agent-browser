//! The existing AuraCall broker wire shape, independent of browser ownership.
//! The dispatcher must match these data against its retained attachment and
//! consume genuine authority before using the original cached browser client.
use serde::{Deserialize, Serialize};
use serde_json::Value;

const INVALID: &str = "broker_transport_request_invalid";
pub(crate) const ACTION: &str = "__broker_transport";

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Binding {
    pub attachment_id: String,
    pub browser_id: String,
    pub profile_id: String,
    pub session_name: String,
    pub target_id: String,
    pub generation: String,
}

impl Binding {
    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        for value in [
            &self.attachment_id,
            &self.browser_id,
            &self.profile_id,
            &self.session_name,
            &self.target_id,
            &self.generation,
        ] {
            if !bounded_string(value, 4096) {
                return Err(INVALID);
            }
        }
        if self.session_name.len() > 128
            || !self
                .session_name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
        {
            return Err(INVALID);
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct TaskContext {
    pub task_authority: Value,
    pub task_step_id: String,
    pub task_evidence_bytes: u64,
    pub task_name: String,
    pub service_name: String,
    pub agent_name: String,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Request {
    Command {
        #[serde(rename = "requestId")]
        request_id: String,
        binding: Binding,
        method: String,
        params: Value,
        #[serde(rename = "taskContext")]
        task_context: TaskContext,
    },
    Events {
        #[serde(rename = "requestId")]
        request_id: String,
        binding: Binding,
        cursor: u64,
    },
    Detach {
        #[serde(rename = "requestId")]
        request_id: String,
        binding: Binding,
    },
}

impl Request {
    pub(crate) fn identity(&self) -> (&str, &Binding) {
        match self {
            Self::Command {
                request_id,
                binding,
                ..
            }
            | Self::Events {
                request_id,
                binding,
                ..
            }
            | Self::Detach {
                request_id,
                binding,
            } => (request_id, binding),
        }
    }

    /// Exact match only. An opaque binding parsed from caller data is not an
    /// attachment, and a logical lane is never derived from a formal native ID.
    pub(crate) fn require_binding(&self, retained: &Binding) -> Result<(), &'static str> {
        if self.identity().1 != retained {
            return Err("broker_attachment_binding_mismatch");
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Frame {
    id: String,
    action: String,
    broker_request: Request,
}

/// Called after daemon authentication and removal of trusted transport fields.
/// This validates only the closed protocol, never ownership or task authority.
pub(crate) fn decode(value: &Value) -> Result<Request, &'static str> {
    let frame: Frame = serde_json::from_value(value.clone()).map_err(|_| INVALID)?;
    let (request_id, binding) = frame.broker_request.identity();
    if frame.action != ACTION || !bounded_string(&frame.id, 128) || request_id != frame.id {
        return Err(INVALID);
    }
    binding.validate()?;
    if let Request::Command {
        method,
        params,
        task_context,
        ..
    } = &frame.broker_request
    {
        if !bounded_string(method, 128)
            || !params.is_object()
            || params.get("sessionId").is_some()
            || params.get("targetId").is_some()
            || !task_context.task_authority.is_object()
            || !bounded_string(&task_context.task_step_id, 128)
            || task_context.task_evidence_bytes == 0
            || ![
                &task_context.task_name,
                &task_context.service_name,
                &task_context.agent_name,
            ]
            .into_iter()
            .all(|s| bounded_string(s, 4096))
        {
            return Err(INVALID);
        }
        if serde_json::to_vec(task_context).map_err(|_| INVALID)?.len() > 65_536 {
            return Err(INVALID);
        }
    }
    Ok(frame.broker_request)
}

fn bounded_string(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && value.trim() == value && !value.contains('\0')
}

#[cfg(test)]
mod tests;
