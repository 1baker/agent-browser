use super::*;
use serde_json::{json, Value};

const DEADLINE: u64 = 1_800_000_000_000;

fn original() -> Attempt<'static> {
    Attempt {
        attempt: "synthetic-original",
        origin: "https://massive.com",
        profile: "synthetic-profile",
        target: "synthetic-target",
        generation: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        deadline: "synthetic-deadline",
        peer_binding: [0x12; 32],
    }
}

fn document() -> Value {
    json!({
        "version": "massive-private-attempt/v1",
        "context": {
            "attemptRef": "synthetic-original",
            "origin": "https://massive.com",
            "profileRef": "synthetic-profile",
            "targetRef": "synthetic-target",
            "generation": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "deadlineRef": "synthetic-deadline"
        },
        "peerInstanceBindingHex": "1212121212121212121212121212121212121212121212121212121212121212",
        "deadlineEpochMs": DEADLINE,
    })
}

fn frame(body: &[u8]) -> Vec<u8> {
    let mut record = (body.len() as u32).to_be_bytes().to_vec();
    record.extend_from_slice(body);
    record
}

#[test]
fn one_complete_bootstrap_matches_the_trusted_original_attempt() {
    let encoded = serde_json::to_vec(&document()).unwrap();
    assert!(matches_bootstrap(&frame(&encoded), &original(), DEADLINE));
}

#[test]
fn positional_bootstrap_record_refuses() {
    let named = document();
    let positional = json!([
        named["version"],
        named["context"],
        named["peerInstanceBindingHex"],
        named["deadlineEpochMs"]
    ]);
    let encoded = serde_json::to_vec(&positional).unwrap();
    assert!(!matches_bootstrap(&frame(&encoded), &original(), DEADLINE));
}

#[test]
fn positional_bootstrap_context_refuses() {
    let mut named = document();
    let context = &named["context"];
    named["context"] = json!([
        context["attemptRef"],
        context["origin"],
        context["profileRef"],
        context["targetRef"],
        context["generation"],
        context["deadlineRef"]
    ]);
    let encoded = serde_json::to_vec(&named).unwrap();
    assert!(!matches_bootstrap(&frame(&encoded), &original(), DEADLINE));
}

#[test]
fn a_bootstrap_cannot_change_any_owner_binding() {
    for (path, changed) in [
        ("/version", json!("massive-private-attempt/v2")),
        ("/context/attemptRef", json!("other-attempt")),
        ("/context/origin", json!("https://example.invalid")),
        ("/context/profileRef", json!("other-profile")),
        ("/context/targetRef", json!("other-target")),
        ("/context/generation", json!("fe".repeat(32))),
        ("/context/deadlineRef", json!("other-deadline")),
        ("/peerInstanceBindingHex", json!("fe".repeat(32))),
        ("/deadlineEpochMs", json!(DEADLINE + 1)),
    ] {
        let mut changed_doc = document();
        *changed_doc.pointer_mut(path).unwrap() = changed;
        let encoded = serde_json::to_vec(&changed_doc).unwrap();
        assert!(
            !matches_bootstrap(&frame(&encoded), &original(), DEADLINE),
            "{path}"
        );
    }
}

#[test]
fn missing_extra_duplicate_and_non_integer_fields_refuse() {
    let mut missing = document();
    missing["context"]
        .as_object_mut()
        .unwrap()
        .remove("generation");
    let mut extra = document();
    extra["context"]["unexpected"] = json!(true);
    let mut extra_field = document();
    extra_field["unexpected"] = json!(true);
    let mut decimal = document();
    decimal["deadlineEpochMs"] = json!(DEADLINE as f64);
    for rejected in [missing, extra, extra_field, decimal] {
        let encoded = serde_json::to_vec(&rejected).unwrap();
        assert!(!matches_bootstrap(&frame(&encoded), &original(), DEADLINE));
    }
    let valid_json = serde_json::to_string(&document()).unwrap();
    let duplicate_version = format!(
        "{{\"version\":\"massive-private-attempt/v1\",{}",
        &valid_json[1..]
    );
    let duplicate_attempt = valid_json.replacen(
        r#""attemptRef":"synthetic-original""#,
        r#""attemptRef":"synthetic-original","attemptRef":"synthetic-original""#,
        1,
    );
    for duplicate in [duplicate_version, duplicate_attempt] {
        assert!(!matches_bootstrap(
            &frame(duplicate.as_bytes()),
            &original(),
            DEADLINE
        ));
    }
}

#[test]
fn empty_truncated_oversized_and_concatenated_records_refuse() {
    let encoded = serde_json::to_vec(&document()).unwrap();
    let mut oversized = encoded.clone();
    oversized.resize(8 * 1024 + 1, b' ');
    let valid = frame(&encoded);
    let mut concatenated = valid.clone();
    concatenated.extend_from_slice(&valid);
    let mut extra_json = encoded.clone();
    extra_json.extend_from_slice(&encoded);
    for rejected in [
        &[][..],
        &valid[..3],
        &valid[..valid.len() - 1],
        &frame(&oversized),
        &frame(&[0xff]),
        &frame(&extra_json),
        &concatenated,
    ] {
        assert!(!matches_bootstrap(rejected, &original(), DEADLINE));
    }
}

#[test]
fn matching_values_cannot_supply_an_invalid_original_scope_or_deadline() {
    let mut invalid_scope = original();
    invalid_scope.generation = "not-a-generation";
    let mut matching = document();
    matching["context"]["generation"] = json!(invalid_scope.generation);
    assert!(!matches_bootstrap(
        &frame(&serde_json::to_vec(&matching).unwrap()),
        &invalid_scope,
        DEADLINE,
    ));
    for invalid_deadline in [0, 1 << 53] {
        let mut matching = document();
        matching["deadlineEpochMs"] = json!(invalid_deadline);
        assert!(!matches_bootstrap(
            &frame(&serde_json::to_vec(&matching).unwrap()),
            &original(),
            invalid_deadline,
        ));
    }
}
