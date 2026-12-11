use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::process::Command;

const ROUTE_A: &str = "https://viewer.example.test/guacamole/#/client/a";
const ROUTE_B: &str = "https://viewer.example.test/guacamole/#/client/b";

#[test]
fn open_viewers_opens_two_routes_then_reuses_tabs_through_authelia() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let mut pending_signin = None;
        let mut list_after_open = 0;
        let mut tabs = BTreeMap::<String, Value>::new();
        let mut opened = Vec::new();
        let mut activated = Vec::new();
        for connection in listener.incoming() {
            let mut connection = connection.unwrap();
            let mut request = String::new();
            let mut reader = BufReader::new(&mut connection);
            reader.read_line(&mut request).unwrap();
            let (method, rest) = request.split_once(' ').unwrap();
            let target = rest.split_once(' ').unwrap().0;
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                if header == "\r\n" || header.is_empty() {
                    break;
                }
            }
            let body = match (method, target) {
                ("GET", "/stop-fixture") => break,
                ("GET", "/json/list") => {
                    if pending_signin.is_some() {
                        list_after_open += 1;
                        if list_after_open == 2 {
                            let (id, destination): (String, String) =
                                pending_signin.take().unwrap();
                            tabs.get_mut(&id).unwrap()["url"] = json!(destination);
                        }
                    }
                    Value::Array(tabs.values().cloned().collect())
                }
                ("PUT", path) if path.starts_with("/json/new?") => {
                    let encoded = path.strip_prefix("/json/new?").unwrap();
                    let url = url::form_urlencoded::parse(encoded.as_bytes())
                        .next()
                        .unwrap()
                        .0
                        .into_owned();
                    opened.push(url.clone());
                    let id = format!("tab-{}", opened.len());
                    if url == ROUTE_B {
                        let mut return_url = url::Url::parse(ROUTE_B).unwrap();
                        let fragment = return_url.fragment().unwrap().to_owned();
                        return_url.set_fragment(None);
                        let mut sign_in = url::Url::parse("https://example.org/").unwrap();
                        sign_in
                            .query_pairs_mut()
                            .append_pair("rd", return_url.as_str());
                        sign_in.set_fragment(Some(&fragment));
                        pending_signin = Some((id.clone(), sign_in.to_string()));
                    }
                    let entry = json!({
                        "id": id, "type": "page", "url": url, "title": "fixture-private-title"
                    });
                    tabs.insert(id, entry.clone());
                    entry
                }
                ("GET", path) if path.starts_with("/json/activate/") => {
                    activated.push(path.strip_prefix("/json/activate/").unwrap().to_owned());
                    json!(true)
                }
                _ => panic!("unexpected fixture request"),
            }
            .to_string();
            write!(
                connection,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
        (opened, activated)
    });

    let route = |id, url, state| {
        json!({
            "id": id, "routeId": id, "readiness": {"state": state},
            "routeDescriptor": {"publicOperatorUrl": url,
                "localEmbedUrl": "http://127.0.0.1:8092/fixture-local"},
            "ignoredPrivateData": "fixture-secret-must-not-leak"
        })
    };
    let inventory = json!([
        route("a", ROUTE_A, "ready"),
        route("b", ROUTE_B, "ready"),
        route(
            "c",
            "https://viewer.example.test/guacamole/#/client/c",
            "failed"
        )
    ]);
    let home = std::env::temp_dir().join(format!("open-viewers-{}", std::process::id()));
    fs::create_dir(&home).unwrap();
    let state_dir = home.join(".agent-browser/service");
    fs::create_dir_all(&state_dir).unwrap();
    fs::write(
        state_dir.join("state.json"),
        json!({"routePool": {
            "a": inventory[0],
            "b": inventory[1],
            "c": inventory[2]
        }})
        .to_string(),
    )
    .unwrap();

    let run = |use_environment| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agent-browser"));
        command
            .env_clear()
            .env("HOME", &home)
            .env("AGENT_BROWSER_AUTHELIA_HOST", "example.org");
        if use_environment {
            command.env("AGENT_BROWSER_RDP_ROUTE_POOL_JSON", inventory.to_string());
        }
        command
            .args(["remote-view", "open-viewers", "--cdp", &endpoint, "--json"])
            .output()
            .unwrap()
    };
    let first = run(true);
    let second = first.status.success().then(|| run(false));
    fs::remove_dir_all(home).unwrap();
    let address = endpoint.trim_start_matches("http://");
    let mut stop = std::net::TcpStream::connect(address).unwrap();
    stop.write_all(b"GET /stop-fixture HTTP/1.1\r\n\r\n")
        .unwrap();
    let (opened, activated) = server.join().unwrap();

    let verify = |output: std::process::Output| {
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stderr.is_empty());
        let verdict: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            verdict,
            json!({"viewers": [
                {"route_id": "a", "tab_id": "tab-1"},
                {"route_id": "b", "tab_id": "tab-2", "needs_human_signin": "authelia"}
            ]})
        );
    };
    verify(first);
    verify(second.unwrap());
    assert_eq!(opened, [ROUTE_A, ROUTE_B]);
    assert_eq!(activated, ["tab-1", "tab-2"]);
}

#[test]
fn open_viewers_rejects_a_secret_bearing_url_before_contacting_cdp() {
    let inventory = json!([{
        "id": "a",
        "routeId": "a",
        "readiness": {"state": "ready"},
        "routeDescriptor": {
            "publicOperatorUrl":
                "https://viewer.example.test/guacamole/?token=fixture-secret-must-not-leak#/client/a"
        }
    }]);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let output = Command::new(env!("CARGO_BIN_EXE_agent-browser"))
        .env_clear()
        .env("HOME", std::env::var_os("HOME").unwrap())
        .env("AGENT_BROWSER_RDP_ROUTE_POOL_JSON", inventory.to_string())
        .args(["remote-view", "open-viewers", "--cdp", &endpoint])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_eq!(output.stderr, b"invalid Remote View public operator URL\n");
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn open_viewers_requires_authelia_host_before_contacting_cdp() {
    let inventory = json!([{
        "id": "a",
        "routeId": "a",
        "readiness": {"state": "ready"},
        "routeDescriptor": {"publicOperatorUrl": ROUTE_A}
    }]);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let output = Command::new(env!("CARGO_BIN_EXE_agent-browser"))
        .env_clear()
        .env("HOME", std::env::var_os("HOME").unwrap())
        .env("AGENT_BROWSER_RDP_ROUTE_POOL_JSON", inventory.to_string())
        .args(["remote-view", "open-viewers", "--cdp", &endpoint])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_eq!(
        output.stderr,
        b"open-viewers requires AGENT_BROWSER_AUTHELIA_HOST\n"
    );
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}
