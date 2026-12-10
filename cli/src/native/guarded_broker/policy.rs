//! Fixed consequence vocabulary for the retained native broker.
//! Adapted from c78f7515; this is classification, never permission admission.

/// Stable consequence category used by agentic confirmation policy and
/// approval receipts. Categories describe what an action can change, not the
/// caller's claimed intent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionConsequence {
    ReadOnly,
    Navigation,
    PageMutation,
    ExternalMutation,
    FileTransfer,
    Credentials,
    ScriptExecution,
    BrowserLifecycle,
    ControlPlane,
}

impl ActionConsequence {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::Navigation => "navigation",
            Self::PageMutation => "page_mutation",
            Self::ExternalMutation => "external_mutation",
            Self::FileTransfer => "file_transfer",
            Self::Credentials => "credentials",
            Self::ScriptExecution => "script_execution",
            Self::BrowserLifecycle => "browser_lifecycle",
            Self::ControlPlane => "control_plane",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "read_only" => Some(Self::ReadOnly),
            "navigation" => Some(Self::Navigation),
            "page_mutation" => Some(Self::PageMutation),
            "external_mutation" => Some(Self::ExternalMutation),
            "file_transfer" => Some(Self::FileTransfer),
            "credentials" => Some(Self::Credentials),
            "script_execution" => Some(Self::ScriptExecution),
            "browser_lifecycle" => Some(Self::BrowserLifecycle),
            "control_plane" => Some(Self::ControlPlane),
            _ => None,
        }
    }

    pub fn authority_rank(self) -> u8 {
        match self {
            Self::ReadOnly => 0,
            Self::Navigation => 1,
            Self::PageMutation => 2,
            Self::ExternalMutation => 3,
            Self::FileTransfer => 4,
            Self::Credentials => 5,
            Self::ScriptExecution => 6,
            Self::BrowserLifecycle => 7,
            Self::ControlPlane => 8,
        }
    }
}

pub fn action_consequence(action: &str) -> ActionConsequence {
    match action {
        "url" | "title" | "content" | "read_page" | "inspect" | "snapshot" | "screenshot"
        | "gettext" | "getattribute" | "gethtml" | "getstyles" | "count" | "getbox"
        | "isvisible" | "isenabled" | "ischecked" | "console" | "errors" | "requests"
        | "request_detail" | "cookies_get" | "storage_get" | "tab_list" | "browser_pid"
        | "wait" | "cdp_url" | "diagnostics" | "probe" | "stream_status" | "state_list"
        | "state_show" => ActionConsequence::ReadOnly,
        "task_authority_status" | "broker_attach" => ActionConsequence::ReadOnly,
        "task_authority_reconcile" => ActionConsequence::ControlPlane,
        "navigate" | "back" | "forward" | "reload" | "tab_new" | "tab_switch" | "tab_reopen" => {
            ActionConsequence::Navigation
        }
        "fill" | "type" | "clear" | "focus" | "hover" | "scroll" | "scrollintoview"
        | "setcontent" | "viewport" | "useragent" | "media" | "timezone" | "locale"
        | "geolocation" | "headers" | "offline" => ActionConsequence::PageMutation,
        "click" | "dblclick" | "press" | "select" | "check" | "uncheck" | "ui_action"
        | "dialog" => ActionConsequence::ExternalMutation,
        "upload" | "download" | "wait_for_download" | "file_transfer" | "pdf" => {
            ActionConsequence::FileTransfer
        }
        "credentials_set" | "credentials_delete" | "auth_save" | "auth_delete" | "cookies_set"
        | "cookies_clear" | "storage_set" | "storage_clear" | "permissions" => {
            ActionConsequence::Credentials
        }
        "evaluate" => ActionConsequence::ScriptExecution,
        "launch"
        | "close"
        | "tab_close"
        | "cdp_attach"
        | "cdp_detach"
        | "cdp_free_launch"
        | "external_byop_adopt"
        | "runtime_adopt"
        | "runtime_handoff_prepare"
        | "runtime_handoff_resume"
        | "remote_view_open"
        | "view_takeover" => ActionConsequence::BrowserLifecycle,
        _ => ActionConsequence::ControlPlane,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_broker_authority_policy_preserves_consequences_and_unknown_ceiling() {
        for (action, expected) in [
            ("broker_attach", ActionConsequence::ReadOnly),
            ("diagnostics", ActionConsequence::ReadOnly),
            ("navigate", ActionConsequence::Navigation),
            ("type", ActionConsequence::PageMutation),
            ("ui_action", ActionConsequence::ExternalMutation),
            ("upload", ActionConsequence::FileTransfer),
            ("evaluate", ActionConsequence::ScriptExecution),
            ("cdp_attach", ActionConsequence::BrowserLifecycle),
            ("unrecognized", ActionConsequence::ControlPlane),
        ] {
            assert_eq!(action_consequence(action), expected);
            assert_eq!(ActionConsequence::parse(expected.as_str()), Some(expected));
        }
        assert!(
            ActionConsequence::ExternalMutation.authority_rank()
                > ActionConsequence::ReadOnly.authority_rank()
        );
        assert!(
            ActionConsequence::ControlPlane.authority_rank()
                > ActionConsequence::ScriptExecution.authority_rank()
        );
        assert_eq!(ActionConsequence::parse("arbitrary"), None);
    }
}
