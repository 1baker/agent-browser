//! Private readback for the owner's automatic disposable cleanup.
pub(super) mod timing;

use std::path::Path;

use agent_browser_service_model::ReapBrowserSessionsResult;
use serde_json::json;

use super::browser_session_store::write_private_json_atomic;

pub(super) fn receipt_path() -> Result<std::path::PathBuf, String> {
    Ok(super::service_store::default_service_state_path()?
        .with_file_name("browser-session-reaper.json"))
}

fn error_code(reason: &str) -> &str {
    let code = reason.split(':').next().unwrap_or_default();
    if code.len() <= 96
        && (code.starts_with("browser_")
            || code.starts_with("remote_view_")
            || code.starts_with("service_")
            || code.starts_with("tab_close_"))
        && code
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
    {
        code
    } else {
        "browser_session_reap_failed"
    }
}

/// Record exactly one synchronous pass. A receipt failure never vetoes or
/// repeats the retirement operation. Only bounded counts and codes are stored.
pub(super) fn run_pass(
    path: &Path,
    startup: bool,
    maintenance: impl FnOnce() -> Result<ReapBrowserSessionsResult, String>,
) -> Result<ReapBrowserSessionsResult, String> {
    let mut receipt = json!({
        "schemaVersion": 1,
        "producerPid": std::process::id(),
        "trigger": if startup { "startup" } else { "pressure" },
        "startedAtMs": super::browser_session_host::current_unix_ms(),
        "completedAtMs": null,
        "outcome": "running"
    });
    let _ = write_private_json_atomic(path, &receipt);

    let (result, stages) = timing::record(maintenance);
    receipt["stages"] = json!(stages);
    receipt["completedAtMs"] = json!(super::browser_session_host::current_unix_ms());
    match &result {
        Ok(outcome) => {
            receipt["outcome"] = json!("completed");
            receipt["expiredTabCount"] = json!(outcome.expired_tab_ids.len());
            receipt["expiredSessionCount"] = json!(outcome.expired_session_ids.len());
            receipt["closedBrowserCount"] = json!(outcome.closed_browser_ids.len());
            receipt["deletedDisposableProfileCount"] =
                json!(outcome.deleted_disposable_profile_ids.len());
            receipt["quotaEvictedSessionCount"] = json!(outcome.quota_evicted_session_ids.len());
        }
        Err(reason) => {
            receipt["outcome"] = json!("failed");
            receipt["errorCode"] = json!(error_code(reason));
        }
    }
    let written = write_private_json_atomic(path, &receipt);
    let outcome = result?;
    written.map_err(|_| "browser_session_reap_receipt_write_failed".to_string())?;
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use serde_json::Value;

    #[test]
    fn browser_session_reaper_receipt_records_one_attempt_and_redacts_failure() {
        let path = receipt_path().unwrap();
        let calls = Cell::new(0);

        let outcome = run_pass(&path, false, || {
            calls.set(calls.get() + 1);
            timing::stage("retireDisposables");
            Err("browser_session_idle_readback_required:fixture private detail".into())
        });
        assert!(outcome.is_err());
        let receipt: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(receipt["outcome"], "failed");
        assert_eq!(receipt["trigger"], "pressure");
        assert_eq!(receipt["stages"][0]["stage"], "loadOwner");
        assert_eq!(receipt["stages"][1]["stage"], "retireDisposables");
        assert_eq!(
            receipt["errorCode"],
            "browser_session_idle_readback_required"
        );
        assert!(!receipt.to_string().contains("fixture private detail"));
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let unwritable = path.join("receipt.json");
        let outcome = run_pass(&unwritable, true, || {
            calls.set(calls.get() + 1);
            Ok(ReapBrowserSessionsResult::default())
        });
        assert_eq!(
            outcome.unwrap_err(),
            "browser_session_reap_receipt_write_failed"
        );
        assert_eq!(calls.get(), 2);
    }
}
