use agent_browser_service_model::{
    decode_persisted_service_state_json, encode_prepared_service_state_pretty,
};
use serde_json::Value;

#[test]
fn chromiumq_state_roundtrips_with_canonical_build_labels() {
    let fixture = include_str!("fixtures/chromiumq-state.json");
    let legacy: Value = serde_json::from_str(fixture).unwrap();
    let state = decode_persisted_service_state_json(fixture).unwrap();
    let bytes = encode_prepared_service_state_pretty(&state).unwrap();
    let encoded: Value = serde_json::from_slice(&bytes).unwrap();
    for path in [
        "/displayAllocations/display-fixture/browserBuild",
        "/profiles/profile-fixture/browserBuild",
        "/profiles/profile-fixture/browserCompatibilityEvidence/0/browserBuild",
        "/remoteViewAcquisitionLeases/lease-fixture/previousDisplayAllocation/browserBuild",
        "/browserCapabilityRegistry/browserExecutables/0/buildLabel",
        "/browserCapabilityRegistry/browserPreferenceBindings/0/browserBuild",
    ] {
        assert_eq!(
            encoded.pointer(path).and_then(Value::as_str),
            Some("stealthcdp_chromium"),
            "{path}"
        );
    }
    for path in [
        "/displayAllocations/other-display/browserBuild",
        "/browserCapabilityRegistry/browserExecutables/0/note",
        "/browserCapabilityRegistry/browserCapabilities/0/browserBuild",
    ] {
        assert_eq!(encoded.pointer(path), legacy.pointer(path), "{path}");
    }
    let roundtrip =
        decode_persisted_service_state_json(std::str::from_utf8(&bytes).unwrap()).unwrap();
    assert_eq!(
        encode_prepared_service_state_pretty(&roundtrip).unwrap(),
        bytes
    );
}
