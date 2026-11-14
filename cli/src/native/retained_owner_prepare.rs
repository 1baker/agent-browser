//! Explicit local-owner construction, stopped before admission or browser work.
//! The scope and construction choice select effects, never policy or authority.

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::manager_effect_policy;

pub(crate) const REQUEST_SCHEMA: &str = "agent-browser.retained-owner-prepare-request.v1";
pub(crate) const RESULT_SCHEMA: &str = "agent-browser.retained-owner-prepare-result.v1";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Request {
    pub schema_version: String,
    pub scope: manager_effect_policy::Request,
    pub construct_shared_host: bool,
}

impl Request {
    pub(crate) fn parse(value: Value) -> Result<Self, String> {
        let mut request: Self =
            serde_json::from_value(value).map_err(|_| "retained_owner_prepare_request_invalid")?;
        if request.schema_version != REQUEST_SCHEMA
            || request.scope.expected_worker_generation.is_some()
        {
            return Err("retained_owner_prepare_request_invalid".into());
        }
        request.scope = manager_effect_policy::Request::parse(
            serde_json::to_value(&request.scope)
                .map_err(|_| "retained_owner_prepare_request_invalid")?,
        )?;
        Ok(request)
    }
}

/// Reuse the strict bounded, no-follow private-file reader. This does not call
/// the policy inspection path, create runtime state, or choose native settings.
pub(crate) fn read_request(path: &Path) -> Result<Request, String> {
    Request::parse(manager_effect_policy::read_private_value(path)?)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OwnerStamp {
    pub native_scope_sha256: String,
    formal_scope_sha256: String,
    profile_sha256: String,
}

/// A read-only preflight over existing records. Expired records may identify an
/// owner; preparation never renews them or qualifies a future use.
pub(crate) fn existing_owner_stamp(
    scope: &manager_effect_policy::Request,
) -> Result<OwnerStamp, String> {
    let store = super::browser_session_store::BrowserSessionSqliteStore::open_read_only(
        &super::browser_session_store::BrowserSessionSqliteStore::default_sqlite_path()?,
    )?;
    let native = store.load_session_state()?;
    let catalog = store.load_profile_catalog()?.catalog;
    let native_scope_sha256 = manager_effect_policy::native_scope_fingerprint(&native, scope)?;
    let profile = super::retained_owner_admission::retained_profile(
        &native,
        &catalog,
        &scope.profile_id,
        &scope.session_name,
    )?;
    Ok(OwnerStamp {
        native_scope_sha256,
        formal_scope_sha256: manager_effect_policy::formal_scope_stamp(scope)?,
        profile_sha256: manager_effect_policy::fingerprint(&profile)?,
    })
}

/// Stored configuration of this actual shared host, not a browser-worker,
/// policy-allow or authority witness. Instance identity is Source-generated.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SharedHostWitness {
    pub instance_generation: String,
    pub session_idle_timeout_ms: u64,
    pub native_scope_sha256: String,
    pub constructed_now: bool,
    pub runtime_thread_present: bool,
}

impl SharedHostWitness {
    pub(crate) fn same_instance(&self, other: &Self) -> bool {
        self.instance_generation == other.instance_generation
            && self.session_idle_timeout_ms == other.session_idle_timeout_ms
            && self.native_scope_sha256 == other.native_scope_sha256
            && self.runtime_thread_present == other.runtime_thread_present
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request() -> Value {
        json!({"schemaVersion":REQUEST_SCHEMA,"constructSharedHost":false,"scope":{
            "schemaVersion":manager_effect_policy::REQUEST_SCHEMA,
            "sessionName":"public-owner","sessionId":"public-session","browserId":"public-browser",
            "profileId":"public-profile","tabId":"public-tab","targetId":"public-target",
            "serviceName":"fixture","agentName":"fixture-agent","taskName":"fixture-task",
            "actions":["evaluate"],"origins":["https://example.test"]
        }})
    }

    #[test]
    fn retained_owner_prepare_request_is_explicit_closed_and_has_no_authority_fields() {
        let value = request();
        assert!(!Request::parse(value.clone()).unwrap().construct_shared_host);
        for field in [
            "expiresAtMs",
            "admissionId",
            "sessionIdleTimeoutMs",
            "allow",
        ] {
            let mut wrong = value.clone();
            wrong[field] = json!(true);
            assert!(Request::parse(wrong).is_err(), "{field}");
        }
        let mut wrong = value.clone();
        wrong.as_object_mut().unwrap().remove("constructSharedHost");
        assert!(Request::parse(wrong).is_err());
        let mut wrong = value.clone();
        wrong["scope"]["chatgptMode"] = json!("chat");
        assert!(Request::parse(wrong).is_err());
        let mut wrong = value.clone();
        wrong["scope"]["expectedWorkerGeneration"] = json!(uuid::Uuid::new_v4().to_string());
        assert!(Request::parse(wrong).is_err());
        let mut wrong = value;
        wrong["scope"]["origins"] = json!(["https://example.test/private"]);
        assert!(Request::parse(wrong).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn retained_owner_prepare_reader_refuses_public_symlink_and_hardlink_inputs() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let root = std::env::temp_dir().join(format!("prepare-reader-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("request.json");
        std::fs::write(&path, request().to_string()).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_request(&path).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(read_request(&path).is_ok());
        symlink(&path, root.join("link")).unwrap();
        assert!(read_request(&root.join("link")).is_err());
        std::fs::hard_link(&path, root.join("hardlink")).unwrap();
        assert!(read_request(&path).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
}
