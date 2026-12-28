use serde_json::{json, Value};
use std::io::Write;
use std::process::{Command, Stdio};

#[test]
fn restricted_stdio_exposes_only_workflow_tools_and_refuses_profile_selection() {
    let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap())
        .join(format!("restricted-stdio-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&home).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_agent-browser"))
        .args(["mcp", "serve-restricted"])
        .env_clear()
        .env("HOME", &home)
        .env("AGENT_BROWSER_SOCKET_DIR", home.join("sockets"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})
    )
    .unwrap();
    writeln!(
        input,
        "{}",
        json!({
            "jsonrpc":"2.0","id":2,"method":"tools/call",
            "params":{"name":"browser_open","arguments":{"profileMode":"existing"}}
        })
    )
    .unwrap();
    drop(input);
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let responses: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let mut names: Vec<&str> = responses[0]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "browser_click",
            "browser_close",
            "browser_fill",
            "browser_navigate",
            "browser_open",
            "browser_screenshot",
            "browser_snapshot",
            "browser_tab",
        ]
    );
    assert!(responses[1]
        .to_string()
        .contains("restricted_argument_unavailable"));
    assert!(!home.join("sockets").exists());
    assert!(!home.join(".agent-browser/service/runtime.sqlite3").exists());
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn restricted_startup_checks_rule_source_and_server_arguments() {
    use sha2::{Digest, Sha256};
    let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap())
        .join(format!("restricted-rules-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&home).unwrap();
    let rules = home.join("sanitizer.json");
    let run = |args: &[&str]| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_agent-browser"))
            .args(args)
            .env_clear()
            .env("HOME", &home)
            .env("AGENT_BROWSER_HOME", &home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = writeln!(
            child.stdin.take().unwrap(),
            "{}",
            json!({"jsonrpc":"2.0","id":1,"method":"initialize"})
        );
        child.wait_with_output().unwrap()
    };
    let help = run(&["mcp", "--help"]);
    assert!(help.status.success());
    let help = String::from_utf8_lossy(&help.stdout);
    assert!(help.contains("mcp serve-restricted"));
    assert!(help.contains("--allow-local-origin"));
    let args = ["mcp", "serve-restricted"];
    let built_in = run(&args);
    assert!(built_in.status.success());
    let reply: Value = serde_json::from_slice(&built_in.stdout).unwrap();
    assert_eq!(reply["result"]["serverInfo"]["sanitizerRules"], "built-in");

    let bytes =
        b"{\"minimum_ocr_confidence\":80,\"rules\":[{\"replacement\":\"[organization]\",\"patterns\":[\"fixturetext\"]}]}\n";
    std::fs::write(&rules, bytes).unwrap();
    let configured = run(&args);
    assert!(
        configured.status.success(),
        "{}",
        String::from_utf8_lossy(&configured.stderr)
    );
    let reply: Value = serde_json::from_slice(&configured.stdout).unwrap();
    assert_eq!(
        reply["result"]["serverInfo"]["sanitizerRules"],
        format!("{:x}", Sha256::digest(bytes))
    );
    assert!(!String::from_utf8_lossy(&configured.stdout).contains("fixturetext"));

    std::fs::write(&rules, "invalid").unwrap();
    assert!(!run(&args).status.success());
    std::fs::remove_file(&rules).unwrap();
    std::fs::create_dir(&rules).unwrap();
    assert!(!run(&args).status.success());
    std::fs::remove_dir(&rules).unwrap();

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(home.join("missing-rules.json"), &rules).unwrap();
        assert!(!run(&args).status.success());
        std::fs::remove_file(&rules).unwrap();
    }
    for invalid in [
        vec!["mcp", "serve", "--restricted"],
        vec!["mcp", "serve", "--allow-local-origin", "http://localhost"],
        vec!["mcp", "serve-restricted", "--profile", "unavailable"],
        vec![
            "mcp",
            "serve-restricted",
            "--allow-local-origin",
            "http://localhost/path",
        ],
    ] {
        let refused = run(&invalid);
        assert!(!refused.status.success(), "{invalid:?}");
        assert!(refused.stdout.is_empty());
    }
    assert!(run(&[
        "mcp",
        "serve-restricted",
        "--allow-local-origin",
        "http://localhost"
    ])
    .status
    .success());
    std::fs::remove_dir_all(home).unwrap();
}

// Run only in the private PID/network namespace and throwaway home described
// in the grading command. The subprocess inherits no destination settings.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a real headless browser in a private PID and network namespace"]
fn restricted_headless_browser_e2e() {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use std::io::{BufRead, BufReader, Read};
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::time::Duration;

    let root = PathBuf::from(
        std::env::var_os("AGENT_BROWSER_RESTRICTED_E2E_ROOT").expect("isolated fixture root"),
    );
    assert!(root.is_absolute());
    assert_eq!(root, root.canonicalize().unwrap());
    assert_eq!(
        std::fs::metadata(&root).unwrap().permissions().mode() & 0o077,
        0
    );
    let home = root.join("home");
    assert_eq!(std::env::var_os("HOME").as_deref(), Some(home.as_os_str()));
    assert_eq!(home, home.canonicalize().unwrap());
    assert_eq!(
        home.read_dir().unwrap().count(),
        0,
        "fixture home must be empty"
    );
    for namespace in ["net", "pid"] {
        let previous = std::env::var(format!(
            "AGENT_BROWSER_RESTRICTED_E2E_HOST_{}",
            namespace.to_uppercase()
        ))
        .expect("host namespace identity");
        let current = std::fs::read_link(format!("/proc/self/ns/{namespace}")).unwrap();
        assert_ne!(
            current.to_str().unwrap(),
            previous,
            "fixture needs its own {namespace} namespace"
        );
    }
    let chrome = PathBuf::from(
        std::env::var_os("AGENT_BROWSER_RESTRICTED_E2E_CHROME").expect("local test browser path"),
    );
    assert!(chrome.is_absolute() && chrome.is_file());
    let sockets = root.join("sockets");
    let scratch = root.join("tmp");
    let rules = home.join(".agent-browser");
    for directory in [&sockets, &scratch, &rules] {
        std::fs::create_dir(directory).unwrap();
    }
    std::fs::write(
        rules.join("sanitizer.json"),
        br#"{"minimum_ocr_confidence":80,"rules":[{"replacement":"[organization]","patterns":["fixturequartz"]}]}"#,
    )
    .unwrap();

    let page = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", page.local_addr().unwrap());
    std::thread::spawn(move || {
        let body = r#"<!doctype html><main><p>fixturequartz</p><button id="change" onclick="this.textContent='Finished'">Change</button></main>"#;
        for mut request in page.incoming().map_while(Result::ok) {
            let _ = request.set_read_timeout(Some(Duration::from_secs(2)));
            let mut input = [0_u8; 4096];
            if request.read(&mut input).is_ok() {
                let _ = write!(request, "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            }
        }
    });

    let mut child = Command::new(env!("CARGO_BIN_EXE_agent-browser"))
        .args(["mcp", "serve-restricted", "--allow-local-origin", &origin])
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("HOME", &home)
        .env("AGENT_BROWSER_HOME", &rules)
        .env("AGENT_BROWSER_SOCKET_DIR", &sockets)
        .env("AGENT_BROWSER_EXECUTABLE_PATH", chrome)
        .env("TMPDIR", &scratch)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_RUNTIME_DIR", &sockets)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    let stdout = child.stdout.take().unwrap();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    let mut count = 0;
    let mut call = |name: &str, args: Value| {
        count += 1;
        writeln!(
            input,
            "{}",
            json!({"jsonrpc":"2.0","id":count,"method":"tools/call",
            "params":{"name":name,"arguments":args}})
        )
        .unwrap();
        let wire = receiver
            .recv_timeout(Duration::from_secs(90))
            .expect("bounded MCP response");
        let reply: Value = serde_json::from_str(&wire).unwrap();
        assert_eq!(reply["id"], count);
        assert!(reply.get("error").is_none(), "{reply}");
        reply["result"]["content"].clone()
    };
    let opened = call(
        "browser_open",
        json!({"taskKey":"e2e","taskName":"Local page","url":origin}),
    );
    let opened: Value = serde_json::from_str(opened[0]["text"].as_str().unwrap()).unwrap();
    let task = opened["taskId"].as_str().unwrap();
    let snapshot = call("browser_snapshot", json!({"taskId":task}));
    assert!(snapshot.to_string().contains("[organization]"));
    assert!(!snapshot.to_string().contains("fixturequartz"));
    let capture = |content: Value| {
        assert_eq!(content[0]["type"], "image");
        assert_eq!(content[0]["mimeType"], "image/png");
        let bytes = STANDARD
            .decode(content[0]["data"].as_str().unwrap())
            .unwrap();
        assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        let size: Value = serde_json::from_str(content[1]["text"].as_str().unwrap()).unwrap();
        assert_eq!(size["sizeBytes"], bytes.len());
        assert!(size.get("path").is_none());
        bytes
    };
    let before = capture(call("browser_screenshot", json!({"taskId":task})));
    call("browser_click", json!({"taskId":task,"selector":"#change"}));
    let after = capture(call("browser_screenshot", json!({"taskId":task})));
    assert_ne!(before, after);
    assert!(call("browser_snapshot", json!({"taskId":task}))
        .to_string()
        .contains("Finished"));
    call("browser_close", json!({"taskId":task}));
    drop(input);
    assert!(child.wait().unwrap().success());
}
