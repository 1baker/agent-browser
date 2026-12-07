//! Namespace shared by the dedicated Baker ingress and ordinary transport guards.

const ROOT: &str = "/api/baker/chromiumq";

/// Reserve the entire namespace on ordinary transports, even if the method,
/// query or child path would be refused by the dedicated listener.
pub(super) fn is_reserved(target: &str) -> bool {
    let path = target.split(['?', '#']).next().unwrap_or(target);
    path.strip_prefix(ROOT)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

pub(super) const HTTP_REFUSED: &[u8] =
    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Operation<'a> {
    Create,
    View(&'a str),
    Input(&'a str),
    Stream(&'a str),
}

/// Select an operation only from its canonical origin-form request target.
pub(super) fn operation<'a>(method: &str, target: &'a str, websocket: bool) -> Option<Operation<'a>> {
    let tail = target.strip_prefix(ROOT)?.strip_prefix("/sessions")?;
    if tail.is_empty() {
        return (method == "POST" && !websocket).then_some(Operation::Create);
    }
    let (id, action) = tail.strip_prefix('/')?.split_once('/')?;
    if id.len() != 32
        || !id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    match (method, action, websocket) {
        ("GET", "view", false) => Some(Operation::View(id)),
        ("POST", "input", false) => Some(Operation::Input(id)),
        ("GET", "stream", true) => Some(Operation::Stream(id)),
        _ => None,
    }
}

const MAX_HEAD_BYTES: usize = 8192;

fn request_operation(head: &[u8]) -> Option<Operation<'_>> {
    if head.len() > MAX_HEAD_BYTES {
        return None;
    }
    let text = std::str::from_utf8(head).ok()?.strip_suffix("\r\n\r\n")?;
    let mut lines = text.split("\r\n");
    let mut request = lines.next()?.split(' ');
    let method = request.next()?;
    let target = request.next()?;
    if request.next() != Some("HTTP/1.1") || request.next().is_some() {
        return None;
    }
    let mut upgrade = false;
    let mut connection_upgrade = false;
    for line in lines {
        let (name, value) = line.split_once(':')?;
        if name.is_empty()
            || !name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            || value.bytes().any(|byte| byte.is_ascii_control() && byte != b'\t')
        {
            return None;
        }
        if name.eq_ignore_ascii_case("upgrade") {
            if upgrade || !value.trim().eq_ignore_ascii_case("websocket") {
                return None;
            }
            upgrade = true;
        }
        if name.eq_ignore_ascii_case("connection")
            && value.split(',').any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
        {
            connection_upgrade = true;
        }
    }
    if upgrade != connection_upgrade {
        return None;
    }
    operation(method, target, upgrade)
}

/// Read one bounded header without consuming any body or WebSocket frame.
async fn read_request_head<R: tokio::io::AsyncRead + Unpin>(
    stream: &mut R,
) -> std::io::Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;

    let mut head = Vec::new();
    while head.len() < MAX_HEAD_BYTES {
        head.push(stream.read_u8().await?);
        if head.ends_with(b"\r\n\r\n") {
            return request_operation(&head)
                .is_some()
                .then_some(head)
                .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidData));
        }
    }
    Err(std::io::ErrorKind::InvalidData.into())
}

#[cfg(target_os = "linux")]
pub(super) async fn accept_private_request(
    listener: &tokio::net::UnixListener,
) -> std::io::Result<(tokio::net::UnixStream, Vec<u8>)> {
    let (mut socket, _) = listener.accept().await?;
    if !is_current_proxy_peer(&socket).await {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    let head =
        tokio::time::timeout(std::time::Duration::from_secs(2), read_request_head(&mut socket))
            .await
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))??;
    // A proxy can exit between accept and the last byte of the request.
    if !is_current_proxy_peer(&socket).await {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    Ok((socket, head))
}

#[cfg(target_os = "linux")]
const SOCKET_LEAF: &str = "chromiumq-ingress.sock";

#[cfg(target_os = "linux")]
pub(super) fn bind_private_listener(
    runtime_dir: &std::path::Path,
) -> std::io::Result<tokio::net::UnixListener> {
    use std::fs::OpenOptions;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(runtime_dir)?;
    let metadata = dir.metadata()?;
    if !runtime_dir.is_absolute()
        || metadata.mode() & 0o7777 != 0o700
        || metadata.uid() != unsafe { libc::geteuid() }
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "unqualified Baker ingress runtime directory",
        ));
    }
    let pinned_path = std::path::PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
    // Binding must never remove or replace a socket that another owner holds.
    tokio::net::UnixListener::bind(pinned_path.join(SOCKET_LEAF))
}

#[cfg(target_os = "linux")]
pub(super) async fn is_current_proxy_peer(socket: &tokio::net::UnixStream) -> bool {
    let Ok(peer) = socket.peer_cred() else {
        return false;
    };
    let Some(pid) = peer.pid().and_then(|pid| u32::try_from(pid).ok()) else {
        return false;
    };
    if peer.uid() != unsafe { libc::geteuid() } {
        return false;
    }
    let mut command = tokio::process::Command::new("systemctl");
    command
        .args([
            "--user",
            "show",
            "agent-browser-viewer-proxy.service",
            "--property=MainPID",
            "--value",
            "--no-pager",
        ])
        .kill_on_drop(true);
    let Ok(Ok(output)) =
        tokio::time::timeout(std::time::Duration::from_secs(2), command.output()).await
    else {
        return false;
    };
    output.status.success() && matches_main_pid(pid, &output.stdout)
}

#[cfg(target_os = "linux")]
fn matches_main_pid(peer_pid: u32, reported: &[u8]) -> bool {
    let expected = peer_pid.to_string();
    peer_pid != 0 && reported.strip_suffix(b"\n") == Some(expected.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::{is_reserved, operation, Operation};

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn dedicated_baker_listener_requires_private_directory_and_refuses_replacement() {
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};

        struct Fixture(std::path::PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let directory = std::env::temp_dir().join(format!("baker-ingress-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        let fixture = Fixture(directory);
        let directory = fixture.0.as_path();
        let link = directory.join("alias");
        std::os::unix::fs::symlink(directory, &link).unwrap();
        assert!(super::bind_private_listener(&link).is_err());
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o755))
            .unwrap();
        assert!(super::bind_private_listener(directory).is_err());

        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))
            .unwrap();
        let listener = super::bind_private_listener(directory).unwrap();
        let socket = directory.join(super::SOCKET_LEAF);
        assert!(std::fs::symlink_metadata(socket).unwrap().file_type().is_socket());
        assert!(super::bind_private_listener(directory).is_err());
        drop(listener);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dedicated_baker_peer_requires_exact_nonzero_current_main_pid() {
        assert!(super::matches_main_pid(123, b"123\n"));
        for output in [b"".as_slice(), b"0\n", b"124\n", b"123\n124\n", b" 123\n"] {
            assert!(!super::matches_main_pid(123, output));
        }
        assert!(!super::matches_main_pid(0, b"0\n"));
    }

    #[tokio::test]
    async fn dedicated_baker_read_head_preserves_the_body_and_refuses_oversize() {
        let head = b"POST /api/baker/chromiumq/sessions HTTP/1.1\r\nContent-Length: 2\r\n\r\n";
        let wire = [head.as_slice(), b"{}"].concat();
        let mut stream = wire.as_slice();
        assert_eq!(super::read_request_head(&mut stream).await.unwrap(), head);
        assert_eq!(stream, b"{}");

        let oversized = vec![b'X'; super::MAX_HEAD_BYTES + 1];
        let mut stream = oversized.as_slice();
        let error = super::read_request_head(&mut stream).await.unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(stream, b"X");
    }

    #[test]
    fn dedicated_baker_request_head_requires_exact_http_and_upgrade_agreement() {
        let target = "/api/baker/chromiumq/sessions/0123456789abcdef0123456789abcdef/stream";
        let head = format!(
            "GET {target} HTTP/1.1\r\nConnection: keep-alive, Upgrade\r\nUpgrade: websocket\r\n\r\n"
        );
        assert!(matches!(super::request_operation(head.as_bytes()), Some(Operation::Stream(_))));
        for head in [
            format!("GET {target} HTTP/1.1\r\nUpgrade: websocket\r\n\r\n"),
            format!("GET {target} HTTP/1.0\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n"),
            format!("GET {target} HTTP/1.1\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nUpgrade: websocket\r\n\r\n"),
        ] {
            assert_eq!(super::request_operation(head.as_bytes()), None);
        }
        let create = b"POST /api/baker/chromiumq/sessions HTTP/1.1\r\nContent-Length: 0\r\n\r\n";
        assert_eq!(super::request_operation(create), Some(Operation::Create));
    }

    #[test]
    fn dedicated_baker_operations_enforce_canonical_method_and_transport() {
        let base = "/api/baker/chromiumq/sessions";
        let id = "0123456789abcdef0123456789abcdef";
        assert_eq!(operation("POST", base, false), Some(Operation::Create));
        for (method, action, upgrade, expected) in [
            ("GET", "view", false, Operation::View(id)),
            ("POST", "input", false, Operation::Input(id)),
            ("GET", "stream", true, Operation::Stream(id)),
        ] {
            let path = format!("{base}/{id}/{action}");
            assert_eq!(operation(method, &path, upgrade), Some(expected));
            assert_eq!(operation(method, &path, !upgrade), None);
            assert_eq!(operation("DELETE", &path, upgrade), None);
            assert_eq!(operation(method, &format!("{path}?x=1"), upgrade), None);
        }
        for tail in [
            "/",
            "/BAD/view",
            "/0123456789ABCDEF0123456789ABCDEF/view",
            "/0123456789abcdef0123456789abcdef//view",
            "?x=1",
        ] {
            assert_eq!(operation("GET", &format!("{base}{tail}"), false), None);
        }
    }


    #[test]
    fn dedicated_baker_namespace_stays_off_the_ordinary_transport() {
        for target in [
            "/api/baker/chromiumq/sessions",
            "/api/baker/chromiumq/sessions/0123456789abcdef0123456789abcdef/view",
            "/api/baker/chromiumq/sessions/0123456789abcdef0123456789abcdef/input",
            "/api/baker/chromiumq/sessions/0123456789abcdef0123456789abcdef/stream",
            "/api/baker/chromiumq/sessions?unexpected=1",
            "/api/baker/chromiumq/unrecognized",
        ] {
            assert!(is_reserved(target), "escaped dedicated namespace: {target}");
        }
        for target in [
            "/api/service/sessions",
            "/api/stream/4848",
            "/api/baker/chromiumq-other/sessions",
        ] {
            assert!(!is_reserved(target), "ordinary path changed: {target}");
        }
    }
}
