use super::*;
use serde_json::json;

fn binding() -> Binding {
    Binding {
        attachment_id: "attachment-fixture".into(),
        browser_id: "native-browser-fixture".into(),
        profile_id: "fixture-profile".into(),
        session_name: "fixture-logical-lane".into(),
        target_id: "fixture-target".into(),
        generation: "fixture-generation".into(),
    }
}

fn frame(operation: &str) -> Value {
    let mut request = json!({"operation":operation,"requestId":"fixture-request",
        "binding":{"attachmentId":"attachment-fixture","browserId":"native-browser-fixture",
            "profileId":"fixture-profile","sessionName":"fixture-logical-lane",
            "targetId":"fixture-target","generation":"fixture-generation"}});
    match operation {
        "command" => {
            request["method"] = json!("Runtime.evaluate");
            request["params"] = json!({"expression":"location.href"});
            request["taskContext"] = json!({"taskAuthority":{"id":"SYNTHETIC_NOT_AUTHORITY"},
                "taskStepId":"fixture-step","taskEvidenceBytes":4096,"taskName":"fixture-task",
                "serviceName":"fixture-service","agentName":"fixture-agent"});
        }
        "events" => request["cursor"] = json!(0),
        _ => {}
    }
    json!({"id":"fixture-request","action":"__broker_transport","brokerRequest":request})
}

#[test]
fn native_broker_protocol_accepts_existing_three_shapes_as_data_only() {
    for operation in ["command", "events", "detach"] {
        let request = decode(&frame(operation)).unwrap();
        assert_eq!(request.identity().0, "fixture-request");
        request.require_binding(&binding()).unwrap();
        if let Request::Events { cursor, .. } = request {
            assert_eq!(cursor, 0);
        }
    }
}

#[test]
fn native_broker_protocol_rejects_each_rebound_attachment_field() {
    for field in [
        "attachmentId",
        "browserId",
        "profileId",
        "sessionName",
        "targetId",
        "generation",
    ] {
        let mut value = frame("events");
        value["brokerRequest"]["binding"][field] = json!("different");
        assert!(
            decode(&value).unwrap().require_binding(&binding()).is_err(),
            "{field}"
        );
    }
}

#[test]
fn native_broker_protocol_rejects_unknown_fields_and_cross_operation_fields() {
    for path in ["outer", "request", "binding", "context"] {
        let mut value = frame("command");
        match path {
            "outer" => value["extra"] = json!(true),
            "request" => value["brokerRequest"]["extra"] = json!(true),
            "binding" => value["brokerRequest"]["binding"]["extra"] = json!(true),
            _ => value["brokerRequest"]["taskContext"]["extra"] = json!(true),
        }
        assert!(decode(&value).is_err(), "{path}");
    }
    for operation in ["events", "detach"] {
        let mut value = frame(operation);
        value["brokerRequest"]["method"] = json!("Browser.close");
        assert!(decode(&value).is_err());
    }
}

#[test]
fn native_broker_protocol_rejects_bad_envelope_cursor_and_missing_authority() {
    let mut value = frame("events");
    value["id"] = json!("different");
    assert!(decode(&value).is_err());
    value = frame("events");
    value["brokerRequest"]["cursor"] = json!(-1);
    assert!(decode(&value).is_err());
    value = frame("command");
    value["brokerRequest"]
        .as_object_mut()
        .unwrap()
        .remove("taskContext");
    assert!(decode(&value).is_err());
    value = frame("command");
    value["brokerRequest"]["taskContext"]["taskEvidenceBytes"] = json!(0);
    assert!(decode(&value).is_err());
}

#[test]
fn native_broker_protocol_rejects_inner_target_override_before_dispatch() {
    for field in ["sessionId", "targetId"] {
        let mut value = frame("command");
        value["brokerRequest"]["params"][field] = json!("foreign");
        assert!(decode(&value).is_err(), "{field}");
    }
}

#[test]
fn native_broker_protocol_does_not_convert_formal_ids_or_missing_profiles() {
    for (field, value) in [
        ("sessionName", json!("session:native:fixture")),
        ("profileId", Value::Null),
        ("generation", json!("")),
    ] {
        let mut packet = frame("detach");
        packet["brokerRequest"]["binding"][field] = value;
        assert!(decode(&packet).is_err());
    }
}
