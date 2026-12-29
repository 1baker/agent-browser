//! Restricted stdio dispatch. Only this process supplies the instance binding.
use std::borrow::Cow;
use std::io::{BufRead, Write};
use std::net::{IpAddr, ToSocketAddrs};

use agent_browser_sanitizer::Sanitizer;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use url::{Host, Url};

use super::{jsonrpc_error, workflow, JsonRpcError};

struct Tool {
    name: &'static str,
    description: &'static str,
    required: &'static [&'static str],
    optional: &'static [&'static str],
}

const TOOLS: &[Tool] = &[
    Tool {
        name: "browser_open",
        description: "Open a disposable headless browser.",
        required: &["taskKey", "taskName", "url"],
        optional: &[],
    },
    Tool {
        name: "browser_navigate",
        description: "Navigate this task's current tab.",
        required: &["taskId", "url"],
        optional: &[],
    },
    Tool {
        name: "browser_snapshot",
        description: "Read a sanitized accessibility snapshot.",
        required: &["taskId"],
        optional: &["selector"],
    },
    Tool {
        name: "browser_click",
        description: "Click a selector or snapshot reference.",
        required: &["taskId", "selector"],
        optional: &[],
    },
    Tool {
        name: "browser_fill",
        description: "Fill a selector or snapshot reference.",
        required: &["taskId", "selector", "value"],
        optional: &[],
    },
    Tool {
        name: "browser_screenshot",
        description: "Return a sanitizer-verified PNG.",
        required: &["taskId"],
        optional: &["fullPage", "annotate"],
    },
    Tool {
        name: "browser_tab",
        description: "Manage tabs within this task.",
        required: &["taskId", "operation"],
        optional: &["tabId", "tabKey", "url"],
    },
    Tool {
        name: "browser_close",
        description: "Close this task's browser.",
        required: &["taskId"],
        optional: &[],
    },
];

const TAB_OPERATIONS: &[&str] = &["list", "new", "select", "close"];

fn property(field: &str) -> Value {
    match field {
        "fullPage" | "annotate" => json!({"type":"boolean"}),
        "operation" => json!({"type":"string","enum":TAB_OPERATIONS}),
        _ => json!({"type":"string"}),
    }
}

fn tools() -> Vec<Value> {
    TOOLS.iter().map(|tool| {
        let properties: Map<_, _> = tool.required.iter().chain(tool.optional)
            .map(|field| (field.to_string(), property(field))).collect();
        json!({"name":tool.name,"description":tool.description,"inputSchema":{
            "type":"object","additionalProperties":false,"required":tool.required,"properties":properties
        }})
    }).collect()
}

pub(crate) fn validate_arguments(name: &str, args: &Value) -> Result<(), &'static str> {
    let tool = TOOLS
        .iter()
        .find(|tool| tool.name == name)
        .ok_or("restricted_tool_unavailable")?;
    let args = args.as_object().ok_or("restricted_argument_invalid")?;
    for (field, value) in args {
        if !tool.required.contains(&field.as_str()) && !tool.optional.contains(&field.as_str()) {
            return Err("restricted_argument_unavailable");
        }
        let valid = match field.as_str() {
            "fullPage" | "annotate" => value.is_boolean(),
            "operation" => value
                .as_str()
                .is_some_and(|value| TAB_OPERATIONS.contains(&value)),
            "value" => value.is_string(),
            _ => value.as_str().is_some_and(|value| !value.trim().is_empty()),
        };
        if !valid {
            return Err("restricted_argument_invalid");
        }
    }
    if tool.required.iter().any(|field| !args.contains_key(*field)) {
        return Err("restricted_argument_invalid");
    }
    if name == "browser_tab" {
        let operation = args["operation"].as_str().expect("validated operation");
        let prohibited = match operation {
            "new" => args.contains_key("tabId") || !args.contains_key("tabKey"),
            "select" | "close" => args.contains_key("tabKey") || args.contains_key("url"),
            _ => {
                args.contains_key("tabId")
                    || args.contains_key("tabKey")
                    || args.contains_key("url")
            }
        };
        if prohibited {
            return Err("restricted_argument_invalid");
        }
    }
    Ok(())
}

fn http_url(value: &str) -> Result<Url, &'static str> {
    let url = Url::parse(value).map_err(|_| "restricted_address_unavailable")?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("restricted_address_unavailable");
    }
    Ok(url)
}

fn non_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, _, _] = ip.octets();
            ip.is_private()
                || ip.is_link_local()
                || ip.is_loopback()
                || a == 0
                || a >= 224
                || (a == 100 && (64..=127).contains(&b))
                || (a == 198 && matches!(b, 18 | 19))
        }
        IpAddr::V6(ip) => ip.to_ipv4_mapped().map_or_else(
            || ip.segments()[0] & 0xe000 != 0x2000,
            |ipv4| non_public_ip(IpAddr::V4(ipv4)),
        ),
    }
}

pub(crate) fn check_address(value: &str, origins: &[String]) -> Result<(), &'static str> {
    if value == "about:blank" {
        return Ok(());
    }
    let url = http_url(value)?;
    if origins.contains(&url.origin().ascii_serialization()) {
        return Ok(());
    }
    let private = match url.host().expect("host checked") {
        Host::Ipv4(ip) => non_public_ip(ip.into()),
        Host::Ipv6(ip) => non_public_ip(ip.into()),
        Host::Domain(name) => {
            let name = name.trim_end_matches('.');
            if !name.contains('.')
                || [
                    ".localhost",
                    ".local",
                    ".localdomain",
                    ".home.arpa",
                    ".internal",
                ]
                .iter()
                .any(|suffix| name.ends_with(suffix))
            {
                true
            } else {
                let port = url.port_or_known_default().expect("HTTP port");
                let mut answers = (name, port)
                    .to_socket_addrs()
                    .map_err(|_| "restricted_address_unavailable")?
                    .peekable();
                answers.peek().is_none() || answers.any(|addr| non_public_ip(addr.ip()))
            }
        }
    };
    if private {
        Err("restricted_address_unavailable")
    } else {
        Ok(())
    }
}

struct Server<'a> {
    instance: String,
    origins: Vec<String>,
    rule_source: String,
    dispatch: &'a dyn Fn(Value) -> Result<Value, JsonRpcError>,
    may_have_tasks: bool,
}

pub(crate) fn rule_source() -> Result<String, String> {
    let rules = crate::native::observation_sanitizer::restricted_rule_input()?;
    Sanitizer::from_config(&rules)?;
    Ok(match rules {
        Cow::Borrowed(_) => "built-in".to_owned(),
        Cow::Owned(value) => format!("{:x}", Sha256::digest(value.as_bytes())),
    })
}

pub(super) fn run<R: BufRead, W: Write>(
    args: &[String],
    reader: R,
    writer: W,
    transport: &str,
) -> Result<(), String> {
    let mut origins = Vec::new();
    let mut args = args.iter();
    while let Some(flag) = args.next() {
        if flag != "--allow-local-origin" {
            return Err("unknown serve-restricted argument".into());
        }
        let value = args
            .next()
            .ok_or("--allow-local-origin requires an origin")?;
        let url = http_url(value)?;
        if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
            return Err("--allow-local-origin requires an exact HTTP(S) origin".into());
        }
        origins.push(url.origin().ascii_serialization());
    }
    let rule_source = rule_source()?;
    let dispatch = |command| workflow::execute(command, transport);
    Server {
        instance: uuid::Uuid::new_v4().to_string(),
        origins,
        rule_source,
        dispatch: &dispatch,
        may_have_tasks: false,
    }
    .serve(reader, writer)
}

impl Server<'_> {
    fn serve<R: BufRead, W: Write>(mut self, reader: R, mut writer: W) -> Result<(), String> {
        for line in reader.lines() {
            if let Some(response) = self.handle(&line.map_err(|_| "restricted_input_failed")?) {
                writeln!(writer, "{response}").map_err(|_| "restricted_output_failed")?;
                writer.flush().map_err(|_| "restricted_output_failed")?;
            }
        }
        if self.may_have_tasks {
            self.may_have_tasks = false;
            self.cleanup().map_err(|_| "restricted_cleanup_failed")?;
        }
        Ok(())
    }

    fn handle(&mut self, line: &str) -> Option<Value> {
        if line.trim().is_empty() {
            return None;
        }
        let message: Value = match serde_json::from_str(line) {
            Ok(message) => message,
            Err(_) => return Some(jsonrpc_error(Value::Null, -32700, "Parse error", None)),
        };
        if !message.is_object() {
            return Some(jsonrpc_error(Value::Null, -32600, "Invalid Request", None));
        }
        let id = message.get("id")?.clone();
        let result = match message["method"].as_str() {
            Some("initialize") => {
                let mut result = super::initialize_result(message.get("params"));
                result["instructions"] = json!("Use browser_open, browser_navigate, browser_snapshot, browser_click, browser_fill, browser_screenshot, browser_tab and browser_close. Address tasks using taskId.");
                result["serverInfo"]["sanitizerRules"] = json!(self.rule_source);
                Ok(result)
            }
            Some("ping") => Ok(json!({})),
            Some("tools/list") => Ok(json!({"tools":tools()})),
            Some("resources/list") => Ok(json!({"resources":[]})),
            Some("resources/templates/list") => Ok(json!({"resourceTemplates":[]})),
            Some("prompts/list") => Ok(json!({"prompts":[]})),
            Some("tools/call") => self.call(&message["params"]),
            _ => Err(JsonRpcError {
                message: "restricted_method_unavailable",
                ..JsonRpcError::method_not_found("restricted_method_unavailable")
            }),
        };
        Some(match result {
            Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
            Err(error) => jsonrpc_error(id, error.code, error.message, error.data),
        })
    }

    fn call(&mut self, params: &Value) -> Result<Value, JsonRpcError> {
        let name = params["name"].as_str().unwrap_or_default();
        let args = &params["arguments"];
        validate_arguments(name, args).map_err(restricted_invalid_params)?;
        if name == "browser_open" {
            self.may_have_tasks = true;
        }
        let payload = (self.dispatch)(self.command(name, args)).map_err(safe_error)?;
        if name == "browser_screenshot" {
            let image = payload["image"]
                .as_str()
                .ok_or_else(|| restricted_invalid_params("restricted_capture_unavailable"))?;
            let size = payload["sizeBytes"]
                .as_u64()
                .ok_or_else(|| restricted_invalid_params("restricted_capture_unavailable"))?;
            return Ok(json!({"content":[
                {"type":"image","mimeType":"image/png","data":image},
                {"type":"text","text":json!({"sizeBytes":size}).to_string()}
            ]}));
        }
        Ok(json!({"content":[{"type":"text","text":payload.to_string()}]}))
    }

    fn command(&self, name: &str, args: &Value) -> Value {
        let mut request = json!({"id":uuid::Uuid::new_v4().to_string(),"action":"browser_session_restricted",
            "instance":self.instance,"tool":name,"arguments":args,"allowedOrigins":self.origins,
            "sanitizerRules":self.rule_source});
        if name == "browser_open" {
            request["requireHeadless"] = json!(true);
        }
        request
    }

    fn cleanup(&self) -> Result<Value, JsonRpcError> {
        (self.dispatch)(self.command("cleanup", &json!({})))
    }
}

impl Drop for Server<'_> {
    fn drop(&mut self) {
        if self.may_have_tasks {
            let _ = self.cleanup();
        }
    }
}

fn restricted_invalid_params(code: &'static str) -> JsonRpcError {
    JsonRpcError {
        message: code,
        ..JsonRpcError::invalid_params(code)
    }
}

fn safe_error(error: JsonRpcError) -> JsonRpcError {
    let message = error
        .data
        .as_ref()
        .and_then(|data| data["message"].as_str())
        .unwrap_or_default();
    let code = match message.split(':').next().unwrap_or_default() {
        "restricted_task_not_owned" => "restricted_task_not_owned",
        "restricted_task_limit" => "restricted_task_limit",
        "restricted_address_unavailable" => "restricted_address_unavailable",
        "restricted_tab_not_owned" => "restricted_tab_not_owned",
        "restricted_headless_unavailable" => "restricted_headless_unavailable",
        "restricted_sanitizer_rules_changed" => "restricted_sanitizer_rules_changed",
        "sanitize_failed" => "sanitize_failed",
        "sanitize_inconclusive" => "sanitize_inconclusive",
        _ => "restricted_operation_failed",
    };
    // Preserve fixed diagnostic stages without echoing arbitrary detail or
    // operator-provided rule replacements from the existing error string.
    let reason = message.split(':').nth(1);
    if matches!(code, "sanitize_failed" | "sanitize_inconclusive")
        && matches!(
            reason,
            Some("dom_redaction" | "verify_error" | "ocr_inconclusive" | "ocr_match")
        )
    {
        let mut error = restricted_invalid_params(code);
        if let Some(data) = error.data.as_mut() {
            data["reason"] = json!(reason);
        }
        return error;
    }
    restricted_invalid_params(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restricted_stdio_emits_verified_images_and_ends_its_instance_at_eof() {
        use std::cell::RefCell;
        let calls = RefCell::new(Vec::new());
        let dispatch = |request: Value| {
            calls.borrow_mut().push(request.clone());
            match request["tool"].as_str().unwrap() {
                "browser_open" if request["arguments"]["taskKey"] == "refused" => Err(
                    JsonRpcError::invalid_params("restricted_headless_unavailable"),
                ),
                "browser_open" => Ok(json!({"taskId":"fixture-task"})),
                "browser_screenshot" if request["arguments"]["annotate"] == true => Err(
                    JsonRpcError::invalid_params("sanitize_inconclusive:ocr_inconclusive:fixture"),
                ),
                "browser_screenshot" => {
                    Ok(json!({"image":"iVBORw0KGgo=","sizeBytes":8,"path":"unused"}))
                }
                "cleanup" => Ok(json!({})),
                _ => panic!("unexpected owner request"),
            }
        };
        let instance = uuid::Uuid::new_v4().to_string();
        let server = Server {
            instance: instance.clone(),
            origins: Vec::new(),
            rule_source: "built-in".into(),
            dispatch: &dispatch,
            may_have_tasks: false,
        };
        let args = [
            (
                "browser_open",
                json!({"taskKey":"fixture","taskName":"fixture","url":"about:blank"}),
            ),
            ("browser_screenshot", json!({"taskId":"fixture-task"})),
            (
                "browser_screenshot",
                json!({"taskId":"fixture-task","annotate":true}),
            ),
            (
                "browser_open",
                json!({"taskKey":"refused","taskName":"fixture","url":"about:blank"}),
            ),
        ];
        let mut input = String::new();
        for (id, (tool, args)) in args.into_iter().enumerate() {
            input.push_str(
                &json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
                "params":{"name":tool,"arguments":args}})
                .to_string(),
            );
            input.push('\n');
        }
        let mut output = Vec::new();
        server.serve(input.as_bytes(), &mut output).unwrap();
        let replies: Vec<Value> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let image = &replies[1]["result"]["content"][0];
        assert_eq!(
            image,
            &json!({"type":"image","mimeType":"image/png","data":"iVBORw0KGgo="})
        );
        assert!(!replies[1].to_string().contains("unused"));
        assert_eq!(
            replies[2]["error"]["data"]["message"],
            "sanitize_inconclusive"
        );
        assert_eq!(replies[2]["error"]["data"]["reason"], "ocr_inconclusive");
        assert_eq!(replies[2]["error"]["message"], "sanitize_inconclusive");
        assert!(replies[2].get("result").is_none());
        assert_eq!(
            replies[3]["error"],
            json!({
                "code": -32602,
                "message": "restricted_headless_unavailable",
                "data": {"message": "restricted_headless_unavailable"}
            })
        );
        let calls = calls.into_inner();
        assert_eq!(calls.len(), 5);
        assert_eq!(calls[0]["requireHeadless"], true);
        assert!(calls.iter().all(|call| call["instance"] == instance));
        assert_eq!(calls[4]["tool"], "cleanup");
    }

    #[test]
    fn restricted_address_rejects_local_and_unsupported_hosts() {
        let origins = vec!["http://127.0.0.1:8123".to_owned()];
        for denied in [
            "file:///example",
            "data:text/html,example",
            "javascript:void(0)",
            "chrome://settings",
            "about:config",
            "http://127.1",
            "http://0x7f000001",
            "http://169.254.169.254",
            "http://10.1.2.3",
            "http://172.16.8.9",
            "http://192.168.0.7",
            "http://[::1]",
            "http://[::ffff:127.0.0.1]",
            "http://[fe80::1]",
            "http://[fc00::1]",
            "http://machine",
            "http://machine.local.",
            "http://host.localhost",
            "http://127.0.0.1:8124",
            "https://user:secret@93.184.215.14",
        ] {
            assert_eq!(
                check_address(denied, &origins),
                Err("restricted_address_unavailable"),
                "{denied}"
            );
        }
        for allowed in [
            "about:blank",
            "http://127.0.0.1:8123/next",
            "https://93.184.215.14/",
        ] {
            assert_eq!(check_address(allowed, &origins), Ok(()));
        }
    }

    #[test]
    fn restricted_dispatch_rejects_every_unlisted_tool_and_field_before_transport() {
        let mut server = Server {
            instance: uuid::Uuid::new_v4().to_string(),
            origins: Vec::new(),
            rule_source: "built-in".into(),
            dispatch: &|_| panic!("invalid requests must not reach the owner"),
            may_have_tasks: false,
        };
        let mut call = |name: &str, arguments: Value| {
            server
                .handle(
                    &json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                "params":{"name":name,"arguments":arguments}})
                    .to_string(),
                )
                .unwrap()
        };
        for ordinary in super::super::catalog::tools() {
            let name = ordinary["name"].as_str().unwrap();
            if !TOOLS.iter().any(|tool| tool.name == name) {
                assert_eq!(
                    call(name, json!({}))["error"]["data"]["message"],
                    "restricted_tool_unavailable"
                );
            }
        }
        for tool in TOOLS {
            for field in [
                "profile",
                "profileMode",
                "path",
                "screenshotDir",
                "sessionName",
                "lease",
                "host",
                "runtimeProfile",
                "serviceName",
                "agentName",
                "instance",
                "allowedOrigins",
                "noLaunch",
                "capturePath",
                "forceHeadless",
            ] {
                assert_eq!(
                    call(tool.name, json!({(field):"test"}))["error"]["data"]["message"],
                    "restricted_argument_unavailable",
                    "{} {field}",
                    tool.name
                );
            }
        }
        assert!(!server.may_have_tasks);
        for method in ["resources/list", "resources/templates/list", "prompts/list"] {
            let reply = server
                .handle(&json!({"jsonrpc":"2.0","id":1,"method":method}).to_string())
                .unwrap();
            assert_eq!(
                reply["result"].as_object().unwrap().values().next(),
                Some(&json!([]))
            );
        }
        for method in ["resources/read", "prompts/get"] {
            let reply = server
                .handle(&json!({"jsonrpc":"2.0","id":1,"method":method}).to_string())
                .unwrap();
            assert_eq!(reply["error"]["code"], -32601);
        }
    }
}
