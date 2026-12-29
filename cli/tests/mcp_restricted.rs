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
    assert_eq!(
        responses[1]["error"],
        json!({
            "code": -32602,
            "message": "restricted_argument_unavailable",
            "data": {"message": "restricted_argument_unavailable"}
        })
    );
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
    let redirect = format!(
        "http://localhost:{}/refused",
        page.local_addr().unwrap().port()
    );
    std::thread::spawn(move || {
        let body = r#"<!doctype html><main><p>fixturequartz</p><input id="field" oninput="document.querySelector('#filled').textContent=this.value"><p id="filled"></p><button id="change" onclick="this.textContent='Finished'">Change</button></main>"#;
        for mut request in page.incoming().map_while(Result::ok) {
            let _ = request.set_read_timeout(Some(Duration::from_secs(2)));
            let mut input = [0_u8; 4096];
            if let Ok(size) = request.read(&mut input) {
                if input[..size].starts_with(b"GET /redirect ") {
                    let _ = write!(request, "HTTP/1.1 302 Found\r\nLocation: {redirect}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    continue;
                }
                let _ = write!(request, "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            }
        }
    });

    let start = || {
        let mut child = Command::new(env!("CARGO_BIN_EXE_agent-browser"))
            .args(["mcp", "serve-restricted", "--allow-local-origin", &origin])
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("HOME", &home)
            .env("AGENT_BROWSER_HOME", &rules)
            .env("AGENT_BROWSER_SOCKET_DIR", &sockets)
            .env("AGENT_BROWSER_EXECUTABLE_PATH", &chrome)
            .env("AGENT_BROWSER_RUNTIME_HOST", "1")
            .env("TMPDIR", &scratch)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_CACHE_HOME", home.join("cache"))
            .env("XDG_RUNTIME_DIR", &sockets)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        let stdout = child.stdout.take().unwrap();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        (child, input, receiver, 0_u64)
    };
    let request = |server: &mut (
        _,
        std::process::ChildStdin,
        std::sync::mpsc::Receiver<String>,
        u64,
    ),
                   name: &str,
                   args: Value| {
        let (_, input, receiver, count) = server;
        *count += 1;
        writeln!(
            input,
            "{}",
            json!({"jsonrpc":"2.0","id":*count,"method":"tools/call",
            "params":{"name":name,"arguments":args}})
        )
        .unwrap();
        let wire = receiver
            .recv_timeout(Duration::from_secs(90))
            .expect("bounded MCP response");
        let reply: Value = serde_json::from_str(&wire).unwrap();
        assert_eq!(reply["id"], *count);
        reply
    };
    let contents = |reply: Value| {
        assert!(reply.get("error").is_none(), "{reply}");
        reply["result"]["content"].clone()
    };
    let mut first = start();
    let mut call = |name: &str, args: Value| contents(request(&mut first, name, args));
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
    call(
        "browser_fill",
        json!({"taskId":task,"selector":"#field","value":"Filled fixture"}),
    );
    assert!(call("browser_snapshot", json!({"taskId":task}))
        .to_string()
        .contains("Filled fixture"));
    let redirect_url = format!("{origin}/redirect");
    let redirected = request(
        &mut first,
        "browser_navigate",
        json!({"taskId":task,"url":redirect_url}),
    );
    assert_eq!(
        redirected["error"]["data"]["message"],
        "restricted_address_unavailable"
    );
    let refused = request(&mut first, "browser_snapshot", json!({"taskId":task}));
    assert_eq!(
        refused["error"]["data"]["message"],
        "restricted_address_unavailable"
    );
    contents(request(
        &mut first,
        "browser_navigate",
        json!({"taskId":task,"url":origin}),
    ));

    let mut second = start();
    let foreign = request(&mut second, "browser_snapshot", json!({"taskId":task}));
    assert_eq!(
        foreign["error"]["data"]["message"],
        "restricted_task_not_owned"
    );
    let peer = contents(request(
        &mut second,
        "browser_open",
        json!({"taskKey":"e2e","taskName":"Peer","url":origin}),
    ));
    let peer: Value = serde_json::from_str(peer[0]["text"].as_str().unwrap()).unwrap();
    let third = request(
        &mut first,
        "browser_open",
        json!({"taskKey":"third","taskName":"Third","url":origin}),
    );
    assert_eq!(third["error"]["data"]["message"], "restricted_task_limit");

    // Every Chrome in this PID namespace belongs to the fixture. Count the
    // executable so Chrome's rewritten argv cannot hide a surviving process.
    let chrome_executable = chrome.canonicalize().unwrap();
    let owned_browser_count = || {
        std::fs::read_dir("/proc")
            .unwrap()
            .filter_map(Result::ok)
            .filter_map(|entry| std::fs::read_link(entry.path().join("exe")).ok())
            .filter(|executable| executable == &chrome_executable)
            .count()
    };
    assert!(
        owned_browser_count() >= 2,
        "both disposable browser processes must be observable"
    );
    let (mut child, input, _, _) = first;
    drop(input);
    assert!(child.wait().unwrap().success());
    contents(request(
        &mut second,
        "browser_snapshot",
        json!({"taskId":peer["taskId"]}),
    ));
    let second_page = format!("{origin}/second");
    let opened_tab = contents(request(
        &mut second,
        "browser_tab",
        json!({"taskId":peer["taskId"],"operation":"new","tabKey":"second","url":second_page}),
    ));
    let opened_tab: Value = serde_json::from_str(opened_tab[0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(opened_tab["url"], second_page);
    assert_ne!(opened_tab["tabId"], peer["tabId"]);
    let closed = contents(request(
        &mut second,
        "browser_close",
        json!({"taskId":peer["taskId"]}),
    ));
    let closed: Value = serde_json::from_str(closed[0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(closed["closed"], true);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while owned_browser_count() != 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        owned_browser_count(),
        0,
        "browser process remained after ending the first server and explicitly closing the second task"
    );
    let (mut child, input, _, _) = second;
    drop(input);
    assert!(child.wait().unwrap().success());
}
