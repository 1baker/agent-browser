use super::journal::*;
#[cfg(target_os = "linux")]
use std::os::unix::fs::PermissionsExt;
use std::{fs, path::PathBuf};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let path =
            std::env::temp_dir().join(format!("PUBLIC-private-epoch-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&path).unwrap();
        #[cfg(target_os = "linux")]
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        Self(path)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn durable_epoch_reconstruction_cannot_reset_an_original_or_generation_hold() {
    let temp = Fixture::new();
    let identity = ResourceIdentity::public_fixture('a', 'b', 'c');
    let journal = Journal::new(temp.0.join("ledger"), identity.clone());
    let epoch = journal.reserve(&"d".repeat(64)).unwrap();
    drop(epoch);
    drop(journal);
    let restarted = Journal::new(temp.0.join("ledger"), identity);
    assert!(restarted.ordinary().is_err());
    assert!(restarted.projection().is_err());
    assert!(restarted.reserve(&"d".repeat(64)).is_err());
    assert!(Journal::new(
        temp.0.join("ledger"),
        ResourceIdentity::public_fixture('a', 'b', 'e')
    )
    .reserve(&"f".repeat(64))
    .is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn durable_epoch_repeated_scans_never_skip_consumed_records() {
    let t = Fixture::new();
    let j = Journal::new(
        t.0.join("ledger"),
        ResourceIdentity::public_fixture('a', 'b', 'c'),
    );
    drop(j.reserve(&"d".repeat(64)).unwrap());
    for _ in 0..3 {
        assert!(j.ordinary().is_err());
        assert!(j.projection().is_err());
        assert!(j.reserve(&"e".repeat(64)).is_err());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn ordinary_and_projection_leases_exclude_original_reservation() {
    let t = Fixture::new();
    let j = Journal::new(
        t.0.join("ledger"),
        ResourceIdentity::public_fixture('a', 'b', 'c'),
    );
    let ordinary = j.ordinary().unwrap();
    let projection = j.projection().unwrap();
    assert!(j.reserve(&"d".repeat(64)).is_err());
    drop(ordinary);
    assert!(j.reserve(&"d".repeat(64)).is_err());
    drop(projection);
    assert!(j.reserve(&"d".repeat(64)).is_ok());
}

#[cfg(target_os = "linux")]
#[test]
fn unrelated_qualified_resource_is_not_fenced_by_another_profile() {
    let t = Fixture::new();
    let j = Journal::new(
        t.0.join("ledger"),
        ResourceIdentity::public_fixture('a', 'b', 'c'),
    );
    drop(j.reserve(&"d".repeat(64)).unwrap());
    let other = Journal::new(
        t.0.join("ledger"),
        ResourceIdentity::public_fixture('e', 'b', 'c'),
    );
    assert!(other.ordinary().is_ok());
    assert!(other.projection().is_ok());
    assert!(other.reserve(&"d".repeat(64)).is_ok());
}

#[cfg(target_os = "linux")]
#[test]
fn terminal_bookkeeping_preserves_once_and_permanent_projection_restriction() {
    let t = Fixture::new();
    let id = ResourceIdentity::public_fixture('a', 'b', 'c');
    let j = Journal::new(t.0.join("ledger"), id.clone());
    let mut epoch = j.reserve(&"d".repeat(64)).unwrap();
    assert!(epoch
        .transition(Phase::KnownSafeTerminal, Some(&"e".repeat(64)))
        .is_err());
    epoch.transition(Phase::PasswordIntent, None).unwrap();
    assert!(epoch.transition(Phase::PasswordIntent, None).is_err());
    epoch.transition(Phase::PasswordAcknowledged, None).unwrap();
    epoch.transition(Phase::FactorIntent, None).unwrap();
    epoch.transition(Phase::FactorAcknowledged, None).unwrap();
    assert!(epoch.transition(Phase::KnownSafeTerminal, None).is_err());
    epoch
        .transition(Phase::KnownSafeTerminal, Some(&"e".repeat(64)))
        .unwrap();
    drop(epoch);
    drop(j);
    let j = Journal::new(t.0.join("ledger"), id);
    assert!(j.ordinary().is_ok());
    assert!(j.projection().is_err());
    assert!(j.reserve(&"d".repeat(64)).is_err());
    assert!(j.reserve(&"f".repeat(64)).is_ok());
}

#[cfg(target_os = "linux")]
#[test]
fn unknown_cannot_be_reopened_or_changed_into_safe_by_bookkeeping() {
    let t = Fixture::new();
    let j = Journal::new(
        t.0.join("ledger"),
        ResourceIdentity::public_fixture('a', 'b', 'c'),
    );
    let mut epoch = j.reserve(&"d".repeat(64)).unwrap();
    epoch.transition(Phase::PasswordIntent, None).unwrap();
    epoch.transition(Phase::PartialUnknown, None).unwrap();
    assert!(epoch
        .transition(Phase::KnownSafeTerminal, Some(&"e".repeat(64)))
        .is_err());
    drop(epoch);
    assert!(j.ordinary().is_err());
    assert!(j.reserve(&"e".repeat(64)).is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn unsafe_root_record_modes_and_link_aliases_are_refused() {
    use std::os::unix::fs::symlink;
    let t = Fixture::new();
    let root = t.0.join("ledger");
    let id = ResourceIdentity::public_fixture('a', 'b', 'c');
    let j = Journal::new(root.clone(), id.clone());
    drop(j.reserve(&"d".repeat(64)).unwrap());
    let name = root
        .join("a".repeat(64))
        .join(format!("{}.epoch", "d".repeat(64)));
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(j.ordinary().is_err());
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&name, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(j.ordinary().is_err());
    fs::set_permissions(&name, fs::Permissions::from_mode(0o600)).unwrap();
    fs::hard_link(&name, t.0.join("PUBLIC-alias")).unwrap();
    assert!(j.ordinary().is_err());
    fs::remove_file(t.0.join("PUBLIC-alias")).unwrap();
    let bytes = fs::read(&name).unwrap();
    fs::remove_file(&name).unwrap();
    fs::write(t.0.join("PUBLIC-target"), bytes).unwrap();
    symlink(t.0.join("PUBLIC-target"), &name).unwrap();
    assert!(j.ordinary().is_err());
    let alias = t.0.join("alias");
    symlink(&root, &alias).unwrap();
    assert!(Journal::new(alias, id).ordinary().is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn malformed_partial_oversized_unknown_and_orphan_stage_remain_held() {
    let t = Fixture::new();
    let j = Journal::new(
        t.0.join("ledger"),
        ResourceIdentity::public_fixture('a', 'b', 'c'),
    );
    drop(j.reserve(&"d".repeat(64)).unwrap());
    let dir = t.0.join("ledger").join("a".repeat(64));
    let path = dir.join(format!("{}.epoch", "d".repeat(64)));
    let valid = fs::read(&path).unwrap();
    let mut unknown: serde_json::Value = serde_json::from_slice(&valid).unwrap();
    unknown["unexpected"] = serde_json::json!(true);
    for bad in [
        Vec::new(),
        b"{".to_vec(),
        vec![b' '; 4097],
        serde_json::to_vec(&unknown).unwrap(),
    ] {
        fs::write(&path, bad).unwrap();
        assert!(j.ordinary().is_err());
        assert!(j.reserve(&"e".repeat(64)).is_err());
    }
    fs::write(&path, valid).unwrap();
    fs::write(dir.join(".stage-PUBLIC-orphan"), b"PUBLIC").unwrap();
    assert!(j.ordinary().is_err());
    assert!(j.projection().is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn unqualified_activity_excludes_new_scopes_and_reconstructed_hold_excludes_unknown_clients() {
    let t = Fixture::new();
    let root = t.0.join("ledger");
    let j = Journal::new(
        root.clone(),
        ResourceIdentity::public_fixture('a', 'b', 'c'),
    );
    let unqualified = Journal::unscoped(root.clone(), false).unwrap();
    assert!(j.reserve(&"d".repeat(64)).is_err());
    drop(unqualified);
    let epoch = j.reserve(&"d".repeat(64)).unwrap();
    assert!(Journal::unscoped(root.clone(), false).is_err());
    drop(epoch);
    assert!(Journal::unscoped(root.clone(), false).is_err());
    assert!(Journal::unscoped(root, true).is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn canonical_profile_aliases_and_missing_leaf_never_mint_a_fresh_scope() {
    use std::os::unix::fs::symlink;
    let t = Fixture::new();
    let profile = t.0.join("PUBLIC-profile");
    fs::create_dir(&profile).unwrap();
    symlink(&profile, t.0.join("PUBLIC-alias")).unwrap();
    let key = super::profile_key(&profile).unwrap();
    assert_eq!(super::profile_key(&t.0.join("PUBLIC-alias")).unwrap(), key);
    fs::remove_dir(&profile).unwrap();
    assert_eq!(super::profile_key(&profile).unwrap(), key);
    assert!(super::profile_key(std::path::Path::new("PUBLIC-relative")).is_err());
    assert!(super::profile_key(&t.0.join("../PUBLIC-profile")).is_err());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn real_cdp_client_reconstructs_durable_hold_before_any_new_socket() {
    use agent_browser_cdp::client::CdpClient;
    use futures_util::{SinkExt, StreamExt};
    use std::sync::Arc;
    let t = Fixture::new();
    let root = t.0.join("ledger");
    let j = Journal::new(
        root.clone(),
        ResourceIdentity::public_fixture('a', 'b', 'c'),
    );
    let fence = Arc::new(super::NativeFence {
        root,
        profile: Some("a".repeat(64)),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
        let mut requests = 0;
        while let Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text))) =
            socket.next().await
        {
            requests += 1;
            let request: serde_json::Value = serde_json::from_str(&text).unwrap();
            socket
                .send(tokio_tungstenite::tungstenite::Message::Text(
                    serde_json::json!({"id":request["id"],"result":{"public":true}}).to_string(),
                ))
                .await
                .unwrap();
        }
        requests
    });
    let client =
        CdpClient::connect_with_restriction(&format!("ws://{address}"), None, fence.clone())
            .await
            .unwrap();
    assert_eq!(
        client
            .send_command_no_params("PUBLIC.before", None)
            .await
            .unwrap()["public"],
        true
    );
    let cached_publication = client.public_projection_guard().unwrap();
    assert!(j.reserve(&"d".repeat(64)).is_err());
    drop(cached_publication);
    drop(j.reserve(&"d".repeat(64)).unwrap());
    assert!(client
        .send_command_no_params("PUBLIC.forbidden", None)
        .await
        .is_err());
    assert!(client
        .send_raw(r#"{"id":999,"method":"PUBLIC.forbidden"}"#.to_owned())
        .await
        .is_err());
    assert!(client.public_projection_guard().is_err());
    assert_eq!(
        client
            .reconnect_replacement("NOT-A-URL")
            .await
            .err()
            .unwrap(),
        "private_epoch_held"
    );
    drop(client);
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap(),
        1
    );
    assert_eq!(
        CdpClient::connect_with_restriction("NOT-A-URL", None, fence)
            .await
            .err()
            .unwrap(),
        "private_epoch_held"
    );
}

/// Process-global registration is deliberately exercised alone. Ordinary test
/// runs must not mutate another test's default factory.
#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "run alone: process-global Native registration"]
async fn native_default_constructor_consults_durable_store_before_url_or_socket() {
    use agent_browser_cdp::client::{install_native_restriction_factory, CdpClient};
    use std::sync::{Arc, OnceLock};
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    fn factory() -> Arc<dyn agent_browser_cdp::client::DurableRestriction> {
        Arc::new(super::NativeFence {
            root: ROOT.get().unwrap().clone(),
            profile: None,
        })
    }
    let t = Fixture::new();
    let root = t.0.join("ledger");
    ROOT.set(root.clone()).unwrap();
    install_native_restriction_factory(factory).unwrap();
    assert!(install_native_restriction_factory(factory).is_err());
    let journal = Journal::new(root, ResourceIdentity::public_fixture('a', 'b', 'c'));
    drop(journal.reserve(&"d".repeat(64)).unwrap());
    assert_eq!(
        CdpClient::connect("NOT-A-URL").await.err().unwrap(),
        "private_epoch_held"
    );
    assert_eq!(
        CdpClient::connect_with_headers("NOT-A-URL", None)
            .await
            .err()
            .unwrap(),
        "private_epoch_held"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn journal_root_refuses_symlink_ancestors_before_creating_or_opening_records() {
    use std::os::unix::fs::symlink;
    let t = Fixture::new();
    let physical = t.0.join("PUBLIC-parent");
    fs::create_dir(&physical).unwrap();
    symlink(&physical, t.0.join("PUBLIC-parent-alias")).unwrap();
    let j = Journal::new(
        t.0.join("PUBLIC-parent-alias/ledger"),
        ResourceIdentity::public_fixture('a', 'b', 'c'),
    );
    assert!(j.ordinary().is_err());
    assert!(!physical.join("ledger").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn incomplete_transition_store_poisons_the_live_writer_without_cleanup_or_safe_release() {
    let t = Fixture::new();
    let root = t.0.join("ledger");
    let j = Journal::new(
        root.clone(),
        ResourceIdentity::public_fixture('a', 'b', 'c'),
    );
    let mut epoch = j.reserve(&"d".repeat(64)).unwrap();
    epoch.transition(Phase::PasswordIntent, None).unwrap();
    epoch.transition(Phase::PasswordAcknowledged, None).unwrap();
    let stage = root.join("a".repeat(64)).join(".stage-PUBLIC-incomplete");
    fs::write(&stage, b"PUBLIC-partial").unwrap();
    assert!(epoch
        .transition(Phase::KnownSafeTerminal, Some(&"e".repeat(64)))
        .is_err());
    // A live writer must not resume merely because someone removes the artifact.
    // This removal touches only the disposable synthetic fixture.
    fs::remove_file(&stage).unwrap();
    assert!(epoch
        .transition(Phase::KnownSafeTerminal, Some(&"e".repeat(64)))
        .is_err());
    drop(epoch);
    assert!(j.ordinary().is_err());
    assert!(j.reserve(&"f".repeat(64)).is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn existing_dangling_profile_alias_cannot_mint_clearance_for_a_held_original() {
    use std::os::unix::fs::symlink;
    let t = Fixture::new();
    let profile = t.0.join("PUBLIC-profile");
    let alias = t.0.join("PUBLIC-alias");
    fs::create_dir(&profile).unwrap();
    symlink(&profile, &alias).unwrap();
    let original = super::profile_key(&profile).unwrap();
    assert_eq!(super::profile_key(&alias).unwrap(), original);
    let identity =
        ResourceIdentity::captured(original.clone(), "b".repeat(64), "c".repeat(64)).unwrap();
    let journal = Journal::new(t.0.join("ledger"), identity);
    drop(journal.reserve(&"d".repeat(64)).unwrap());
    fs::remove_dir(&profile).unwrap();
    assert!(fs::symlink_metadata(&alias)
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(
        super::profile_key(&alias).is_err(),
        "existing unresolved alias must refuse, never receive a different key"
    );
    assert_eq!(super::profile_key(&profile).unwrap(), original);
    assert!(journal.ordinary().is_err());
    assert!(journal.projection().is_err());
}

fn authelia_wire_header(operation: &str, payload: &[u8]) -> super::channel::Header {
    super::channel::Header {
        version: super::channel::VERSION.into(),
        original_context_digest: "a".repeat(64),
        attachment_binding_digest: "b".repeat(64),
        original_deadline_ref: "PUBLIC-DEADLINE".into(),
        peer_nonce: "c".repeat(64),
        direction: "host-to-native".into(),
        sequence: 3,
        reply_to: 2,
        operation: operation.into(),
        payload_length: payload.len() as u64,
    }
}

#[test]
fn authelia_semantics_password_then_factor_requires_original_and_pre_intent_phase() {
    use super::{
        channel,
        semantics::{decode_use, UseBody},
    };

    let password = br#"{"username":"PUBLIC","password":"TEST_ONLY"}"#;
    let header = authelia_wire_header("PASSWORD_USE", password);
    let wire = channel::encode(&header, password).unwrap();
    assert!(matches!(
        decode_use(&wire, &header, Phase::Reserved),
        Ok(UseBody::Password(value)) if value.username == "PUBLIC" && value.password == "TEST_ONLY"
    ));
    for phase in [
        Phase::PasswordIntent,
        Phase::PasswordAcknowledged,
        Phase::FactorAcknowledged,
        Phase::PartialUnknown,
        Phase::RefusedBeforeInput,
        Phase::KnownSafeTerminal,
    ] {
        assert_eq!(decode_use(&wire, &header, phase).err(), Some(channel::Held));
    }

    let factor = br#"{"code":"012345","validFrom":30000,"validUntil":55000}"#;
    let header = authelia_wire_header("FACTOR_USE", factor);
    let wire = channel::encode(&header, factor).unwrap();
    assert!(matches!(
        decode_use(&wire, &header, Phase::PasswordAcknowledged),
        Ok(UseBody::Factor(value))
            if value.code == "012345" && value.valid_from == 30000 && value.valid_until == 55000
    ));
    for phase in [
        Phase::Reserved,
        Phase::FactorIntent,
        Phase::FactorAcknowledged,
        Phase::PartialUnknown,
    ] {
        assert_eq!(decode_use(&wire, &header, phase).err(), Some(channel::Held));
    }

    let mut different = header.clone();
    different.original_context_digest = "d".repeat(64);
    assert!(decode_use(&wire, &different, Phase::PasswordAcknowledged).is_err());
    let mut wrong_direction = header.clone();
    wrong_direction.direction = "native-to-host".into();
    let wire = channel::encode(&wrong_direction, factor).unwrap();
    assert!(decode_use(&wire, &wrong_direction, Phase::PasswordAcknowledged).is_err());
}

#[test]
fn authelia_semantics_refuses_malformed_or_over_bound_bodies() {
    use super::{channel, semantics::decode_use};

    let passwords: &[&[u8]] = &[
        br#"["PUBLIC","TEST_ONLY"]"#,
        br#"{"username":"PUBLIC","password":"TEST_ONLY","extra":true}"#,
        br#"{"username":"PUBLIC","password":"TEST_ONLY","password":"DUPLICATE"}"#,
        br#"{"username":"PUBLIC"}"#,
        br#"{"username":"PUBLIC","password":false}"#,
        br#"{"username":"","password":"TEST_ONLY"}"#,
        br#"{"username":"BAD\u0000","password":"TEST_ONLY"}"#,
        br#"{"username":"PUBLIC","password":""}"#,
        br#"{"username":"PUBLIC","password":"TEST_ONLY"}{}"#,
        b"{\"username\":\"PUBLIC\",\"password\":\"\xff\"}",
    ];
    for payload in passwords {
        let header = authelia_wire_header("PASSWORD_USE", payload);
        let wire = channel::encode(&header, payload).unwrap();
        assert_eq!(
            decode_use(&wire, &header, Phase::Reserved).err(),
            Some(channel::Held)
        );
    }

    let username_limit = "😀".repeat(256);
    let password_limit = "😀".repeat(2048);
    for (username, password, allowed) in [
        (username_limit.clone(), password_limit.clone(), true),
        (format!("{username_limit}x"), "TEST_ONLY".into(), false),
        ("PUBLIC".into(), format!("{password_limit}x"), false),
    ] {
        let payload = serde_json::to_vec(&serde_json::json!({
            "username": username, "password": password
        }))
        .unwrap();
        let header = authelia_wire_header("PASSWORD_USE", &payload);
        let wire = channel::encode(&header, &payload).unwrap();
        assert_eq!(decode_use(&wire, &header, Phase::Reserved).is_ok(), allowed);
    }

    let factors: &[&[u8]] = &[
        br#"["123456",30000,55000]"#,
        br#"{"code":123456,"validFrom":30000,"validUntil":55000}"#,
        br#"{"code":"12345","validFrom":30000,"validUntil":55000}"#,
        br#"{"code":"1234567","validFrom":30000,"validUntil":55000}"#,
        br#"{"code":"12345X","validFrom":30000,"validUntil":55000}"#,
        br#"{"code":"123456","validFrom":30000,"validUntil":60000}"#,
        br#"{"code":"123456","validFrom":30001,"validUntil":55001}"#,
        br#"{"code":"123456","validFrom":-30000,"validUntil":0}"#,
        br#"{"code":"123456","validFrom":30000.0,"validUntil":55000}"#,
        br#"{"code":"123456","validFrom":9007199254740000,"validUntil":9007199254765000}"#,
    ];
    for payload in factors {
        let header = authelia_wire_header("FACTOR_USE", payload);
        let wire = channel::encode(&header, payload).unwrap();
        assert_eq!(
            decode_use(&wire, &header, Phase::PasswordAcknowledged).err(),
            Some(channel::Held)
        );
    }
}

#[test]
fn authelia_semantics_acknowledgment_requires_own_durable_phase_and_never_claims_terminal() {
    use super::semantics::reply_body;

    let password = br#"{"released":true,"authenticated":false}"#;
    let factor = br#"{"private_input_ack":true,"private_submit_ack":true}"#;
    let held = br#"{"terminal":false,"authenticated":false,"released":false}"#;
    for (op, required, expected) in [
        (
            "PASSWORD_USE",
            Phase::PasswordAcknowledged,
            password.as_slice(),
        ),
        ("FACTOR_USE", Phase::FactorAcknowledged, factor.as_slice()),
    ] {
        assert!(reply_body(op, Phase::Reserved).is_err());
        assert!(reply_body(op, Phase::PartialUnknown).is_err());
        assert_eq!(reply_body(op, required).unwrap(), expected);
    }
    for phase in [
        Phase::FactorAcknowledged,
        Phase::KnownSafeTerminal,
        Phase::PartialUnknown,
    ] {
        for op in ["TERMINAL_READ", "RECONCILE_READ"] {
            assert_eq!(reply_body(op, phase).unwrap(), held);
        }
    }
    assert!(reply_body("CLOCK_READ", Phase::FactorAcknowledged).is_err());
}
