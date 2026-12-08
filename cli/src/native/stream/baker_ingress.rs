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
pub(super) fn operation<'a>(
    method: &str,
    target: &'a str,
    websocket: bool,
) -> Option<Operation<'a>> {
    let tail = target.strip_prefix(ROOT)?.strip_prefix("/sessions")?;
    if tail.is_empty() {
        return (method == "POST" && !websocket).then_some(Operation::Create);
    }
    let (id, action) = tail.strip_prefix('/')?.split_once('/')?;
    if id.len() != 32
        || !id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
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
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            || value
                .bytes()
                .any(|byte| byte.is_ascii_control() && byte != b'\t')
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
            && value
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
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
async fn authenticate_private_request(
    mut socket: tokio::net::UnixStream,
    verify_peer: impl for<'a> Fn(&'a tokio::net::UnixStream) -> PeerVerification<'a>,
) -> std::io::Result<(tokio::net::UnixStream, Vec<u8>)> {
    if !verify_peer(&socket).await {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    let head = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        read_request_head(&mut socket),
    )
    .await
    .map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))??;
    // A proxy can exit between accept and the last byte of the request.
    if !verify_peer(&socket).await {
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
type PeerVerification<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>>;

#[cfg(target_os = "linux")]
fn is_current_proxy_peer(socket: &tokio::net::UnixStream) -> PeerVerification<'_> {
    Box::pin(current_proxy_peer(socket))
}

#[cfg(target_os = "linux")]
async fn current_proxy_peer(socket: &tokio::net::UnixStream) -> bool {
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

/// A read permit covers the ordinary selection through completion. Create
/// obtains a write permit before starting Chromium, so there is no gap between
/// the first listening CDP socket and publication of the owned generation.
#[derive(Default)]
pub(super) struct DispatchFence(tokio::sync::RwLock<bool>);

impl DispatchFence {
    pub(super) async fn ordinary_cdp(&self) -> Option<tokio::sync::RwLockReadGuard<'_, bool>> {
        let permit = self.0.read().await;
        (!*permit).then_some(permit)
    }

    #[cfg(target_os = "linux")]
    async fn clear(&self) {
        *self.0.write().await = false;
    }

    #[cfg(target_os = "linux")]
    pub(super) fn begin_create(&self) -> bool {
        let Ok(mut active) = self.0.try_write() else {
            // Existing dispatch has not finished. The caller can retry create.
            return false;
        };
        if *active {
            return false;
        }
        *active = true;
        true
    }
}

pub(super) static DISPATCH_FENCE: std::sync::LazyLock<DispatchFence> =
    std::sync::LazyLock::new(DispatchFence::default);

#[cfg(target_os = "linux")]
enum LaunchError {
    BeforeLaunch,
    OutcomeUnknown,
}

#[cfg(target_os = "linux")]
use crate::native::browser_session_runtime::BakerCapture;

#[cfg(target_os = "linux")]
type OwnedClose = Box<dyn FnOnce() -> Result<(), String> + Send>;

#[cfg(target_os = "linux")]
struct LaunchedGeneration {
    artifact_path: std::path::PathBuf,
    release_sha256: String,
    browser: OwnedBrowser,
}

#[cfg(target_os = "linux")]
struct OwnedBrowser {
    close: OwnedClose,
    view: std::sync::Arc<dyn Fn() -> BakerCapture + Send + Sync>,
}

#[cfg(target_os = "linux")]
struct CreateReceiver<'a> {
    fence: &'a DispatchFence,
    generation: Option<(String, LaunchedGeneration)>,
}

#[cfg(target_os = "linux")]
impl<'a> CreateReceiver<'a> {
    fn new(fence: &'a DispatchFence) -> Self {
        Self {
            fence,
            generation: None,
        }
    }

    async fn dispatch(
        &mut self,
        stream: &mut (impl tokio::io::AsyncWrite + Unpin),
        head: &[u8],
        launch: impl FnOnce(String) -> Result<LaunchedGeneration, LaunchError> + Send + 'static,
    ) {
        use tokio::io::AsyncWriteExt;

        if let Some(Operation::View(id)) = request_operation(head) {
            if has_empty_body(head) {
                self.view(stream, id).await;
                return;
            }
        }
        if request_operation(head) != Some(Operation::Create) || !has_empty_body(head) {
            let _ = stream.write_all(HTTP_REFUSED).await;
            return;
        }

        let (status, body) = if self.fence.begin_create() {
            let id = uuid::Uuid::new_v4().simple().to_string();
            let attempt = id.clone();
            match tokio::task::spawn_blocking(move || launch(attempt)).await {
                Ok(Ok(owned)) => {
                    let receipt = serde_json::json!({
                        "generation_id": id,
                        "owner": "Baker",
                        "artifact_path": owned.artifact_path,
                        "release_sha256": owned.release_sha256,
                        "sandbox": "required",
                        "durability": "process_local",
                    });
                    self.generation = Some((id, owned));
                    ("201 Created", receipt.to_string())
                }
                Ok(Err(LaunchError::BeforeLaunch)) => {
                    self.fence.clear().await;
                    (
                        "503 Service Unavailable",
                        r#"{"error":"baker_launch_preflight_failed"}"#.into(),
                    )
                }
                // A failed worker reply cannot prove that Chromium never opened
                // CDP. Preserve the fence for the rest of the receiver lifetime.
                _ => (
                    "503 Service Unavailable",
                    r#"{"error":"baker_launch_outcome_unavailable"}"#.into(),
                ),
            }
        } else {
            (
                "409 Conflict",
                r#"{"error":"baker_create_unavailable"}"#.into(),
            )
        };
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            stream.write_all(response.as_bytes()),
        )
        .await;
    }

    async fn view(&mut self, stream: &mut (impl tokio::io::AsyncWrite + Unpin), id: &str) {
        use tokio::io::AsyncWriteExt;

        let mut capture = BakerCapture::Missing;
        if let Some((current, owned)) = &self.generation {
            if current == id {
                let view = owned.browser.view.clone();
                capture = tokio::task::spawn_blocking(move || view())
                    .await
                    .unwrap_or(BakerCapture::Starting);
            }
        }
        let snapshot = match capture {
            BakerCapture::Ready {
                width,
                height,
                jpeg,
                captured_at_ms,
            } => Some((
                "ready",
                width,
                height,
                serde_json::json!({"mime": "image/jpeg", "data": jpeg, "captured_at_ms": captured_at_ms}),
            )),
            BakerCapture::Closed => Some(("closed", 0, 0, serde_json::Value::Null)),
            BakerCapture::Starting => Some(("starting", 0, 0, serde_json::Value::Null)),
            BakerCapture::Missing => None,
        };
        let response = if let Some((state, width, height, frame)) = snapshot {
            let body = serde_json::json!({
                "generation": id,
                "state": state,
                "viewport": {"width": width, "height": height},
                "frame": frame,
            })
            .to_string();
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        } else {
            "HTTP/1.1 404 Not Found\r\nCache-Control: no-store\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
        };
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            stream.write_all(response.as_bytes()),
        )
        .await;
    }

    async fn shutdown(&mut self) {
        if let Some((_, owned)) = self.generation.take() {
            // Runtime close success includes exact owned-process exit proof.
            if matches!(
                tokio::task::spawn_blocking(owned.browser.close).await,
                Ok(Ok(()))
            ) {
                self.fence.clear().await;
            } else {
                eprintln!("Baker chromiumQ shutdown could not prove browser exit");
            }
        }
    }
}

/// Create and view accept no request body or transfer framing.
#[cfg(target_os = "linux")]
fn has_empty_body(head: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(head) else {
        return false;
    };
    let mut content_length = false;
    for line in text.split("\r\n").skip(1) {
        let Some((name, value)) = line.split_once(':') else {
            break;
        };
        if name.eq_ignore_ascii_case("transfer-encoding") {
            return false;
        }
        if name.eq_ignore_ascii_case("content-length") {
            if content_length || value.trim() != "0" {
                return false;
            }
            content_length = true;
        }
    }
    true
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
struct ReleasePin<'a> {
    name: &'a str,
    manifest_sha256: &'a str,
    executable_sha256: &'a str,
}

// Chief's release receipt on work-tracker #1846, comment 7489485812.
#[cfg(target_os = "linux")]
const CHROMIUMQ_RELEASE: ReleasePin<'static> = ReleasePin {
    name: "158.0.8127.36+chromiumq.c5bed60df058.build.8238d211917d",
    manifest_sha256: "2021e3ed01e6eaf28f0d97d78d7fd5a219ff46d45eae4d9c3c745763d91cd411",
    executable_sha256: "98a3e17b4e19e61eb259157e0a2ce719919ad85f253f23f1be285a6c62678389",
};

#[cfg(target_os = "linux")]
fn verify_release(
    release: &std::path::Path,
    manifest_digest: &str,
    executable_digest: &str,
) -> std::io::Result<std::path::PathBuf> {
    use sha2::{Digest, Sha256};
    use std::io::{Error, ErrorKind};

    let executable = release.join("chrome-linux/chrome");
    for (path, expected) in [
        (release.join("manifest.release.json"), manifest_digest),
        (executable.clone(), executable_digest),
    ] {
        // Match the exact immutable generation paths. The mutable current
        // alias and symlinked replacements are outside this release receipt.
        if path.canonicalize()? != path || !path.metadata()?.is_file() {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "unexpected chromiumQ release path",
            ));
        }
        let mut file = std::fs::File::open(path)?;
        let mut hash = Sha256::new();
        std::io::copy(&mut file, &mut hash)?;
        if format!("{:x}", hash.finalize()) != expected {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "chromiumQ release digest mismatch",
            ));
        }
    }
    Ok(executable)
}

#[cfg(target_os = "linux")]
fn launch_pinned_generation(id: String) -> Result<LaunchedGeneration, LaunchError> {
    let home = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or(LaunchError::BeforeLaunch)?;
    launch_verified_generation(&home, &CHROMIUMQ_RELEASE, id, start_owned_browser)
}

#[cfg(target_os = "linux")]
fn launch_verified_generation(
    home: &std::path::Path,
    pin: &ReleasePin<'_>,
    id: String,
    start: impl FnOnce(
        crate::native::browser_session_runtime::BrowserManagerRuntimeConfig,
        bool,
        agent_browser_service_model::BrowserProfileCatalogEntry,
    ) -> Result<OwnedBrowser, LaunchError>,
) -> Result<LaunchedGeneration, LaunchError> {
    use crate::native::browser_session_runtime::BrowserManagerRuntimeConfig;

    let artifact_path = verify_release(
        &home.join(".local/share/chromiumQ").join(pin.name),
        pin.manifest_sha256,
        pin.executable_sha256,
    )
    .map_err(|error| {
        eprintln!("Baker chromiumQ release verification failed: {error}");
        LaunchError::BeforeLaunch
    })?;
    let profile = prepare_profile(home, id).map_err(|error| {
        eprintln!("Baker chromiumQ profile preparation failed: {error}");
        LaunchError::BeforeLaunch
    })?;
    let browser = start(
        BrowserManagerRuntimeConfig {
            executable_path: Some(
                artifact_path
                    .to_str()
                    .ok_or(LaunchError::BeforeLaunch)?
                    .into(),
            ),
            ..Default::default()
        },
        true,
        profile,
    )?;
    Ok(LaunchedGeneration {
        artifact_path,
        release_sha256: pin.manifest_sha256.into(),
        browser,
    })
}

#[cfg(target_os = "linux")]
fn start_owned_browser(
    config: crate::native::browser_session_runtime::BrowserManagerRuntimeConfig,
    sandbox_required: bool,
    profile: agent_browser_service_model::BrowserProfileCatalogEntry,
) -> Result<OwnedBrowser, LaunchError> {
    use crate::native::browser_session_runtime::{BrowserManagerRuntime, BrowserRuntimeDriver};
    use agent_browser_service_model::ManagedBrowserInstance;

    let mut runtime = BrowserManagerRuntime::start_with_sandbox_policy(config, sandbox_required)
        .map_err(|_| LaunchError::BeforeLaunch)?;
    let launch = runtime
        .launch_browser(&profile, None)
        .map_err(|_| LaunchError::OutcomeUnknown)?;
    let browser = ManagedBrowserInstance {
        id: launch.browser_id,
        profile_id: profile.id,
        pid: launch.pid,
        cdp_endpoint: launch.cdp_endpoint,
        desktop: launch.desktop,
        active_session_ids: Vec::new(),
    };
    let view = std::sync::Arc::new(runtime.baker_view_reader(browser.clone()));
    Ok(OwnedBrowser {
        close: Box::new(move || runtime.close_browser(&browser)),
        view,
    })
}

#[cfg(target_os = "linux")]
fn prepare_profile(
    home: &std::path::Path,
    id: String,
) -> Result<agent_browser_service_model::BrowserProfileCatalogEntry, String> {
    use agent_browser_service_model::{BrowserProfileCatalogEntry, BrowserProfileKind};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};

    let profile_root = home.join(".agent-browser/baker-dedicated");
    let mut private_directory = std::fs::DirBuilder::new();
    private_directory.mode(0o700);
    std::fs::create_dir_all(home.join(".agent-browser")).map_err(|error| error.to_string())?;
    match private_directory.create(&profile_root) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.to_string()),
    }
    let metadata = profile_root
        .symlink_metadata()
        .map_err(|error| error.to_string())?;
    if !metadata.is_dir()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o777 != 0o700
        || profile_root.canonicalize().as_deref().ok() != Some(profile_root.as_path())
    {
        return Err("baker_profile_root_unqualified".into());
    }
    let profile_path = profile_root.join(&id);
    private_directory
        .create(&profile_path)
        .map_err(|error| error.to_string())?;
    Ok(BrowserProfileCatalogEntry {
        id,
        name: "Baker".into(),
        user_data_dir: profile_path
            .to_str()
            .ok_or("baker_profile_path_invalid")?
            .into(),
        kind: BrowserProfileKind::Disposable,
    })
}

#[cfg(target_os = "linux")]
struct PublishedListener {
    listener: tokio::net::UnixListener,
    path: std::path::PathBuf,
    identity: (u64, u64),
}

#[cfg(target_os = "linux")]
impl PublishedListener {
    fn bind(runtime_dir: &std::path::Path) -> std::io::Result<Self> {
        let listener = bind_private_listener(runtime_dir)?;
        let path = runtime_dir.join(SOCKET_LEAF);
        let identity = Self::identity_at(&path)?;
        Ok(Self {
            listener,
            path,
            identity,
        })
    }

    fn identity_at(path: &std::path::Path) -> std::io::Result<(u64, u64)> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        let metadata = path.symlink_metadata()?;
        if !metadata.file_type().is_socket() {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        Ok((metadata.dev(), metadata.ino()))
    }

    fn still_published(&self) -> bool {
        Self::identity_at(&self.path).ok() == Some(self.identity)
    }
}

#[cfg(target_os = "linux")]
impl Drop for PublishedListener {
    fn drop(&mut self) {
        if self.still_published() {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) async fn drain_receiver(
    dashboard: impl std::future::Future<Output = ()>,
    terminate: impl std::future::Future,
    stop: tokio::sync::oneshot::Sender<()>,
    receiver: tokio::task::JoinHandle<()>,
) {
    tokio::select! {
        _ = dashboard => {}
        _ = terminate => {}
    }
    let _ = stop.send(());
    let _ = receiver.await;
}

#[cfg(target_os = "linux")]
pub(super) async fn run_receiver(stop: tokio::sync::oneshot::Receiver<()>) {
    let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR").map(std::path::PathBuf::from)
    else {
        return;
    };
    serve_receiver(
        runtime_dir.join("agent-browser-viewer-proxy"),
        stop,
        &DISPATCH_FENCE,
        is_current_proxy_peer,
        launch_pinned_generation,
    )
    .await;
}

#[cfg(target_os = "linux")]
async fn serve_receiver(
    runtime_dir: std::path::PathBuf,
    mut stop: tokio::sync::oneshot::Receiver<()>,
    fence: &DispatchFence,
    verify_peer: impl for<'a> Fn(&'a tokio::net::UnixStream) -> PeerVerification<'a> + Copy,
    launch: impl Fn(String) -> Result<LaunchedGeneration, LaunchError> + Clone + Send + 'static,
) {
    let mut receiver = CreateReceiver::new(fence);
    let mut listener = None::<PublishedListener>;
    let mut rebind = tokio::time::interval(std::time::Duration::from_secs(1));
    loop {
        tokio::select! {
            biased;
            _ = &mut stop => break,
            _ = rebind.tick() => {
                if !listener.as_ref().is_some_and(PublishedListener::still_published) {
                    listener = PublishedListener::bind(&runtime_dir).ok();
                }
            }
            request = async {
                let Some(bound) = &listener else {
                    return std::future::pending().await;
                };
                bound.listener.accept().await
            } => {
                if let Ok((socket, _)) = request {
                    let Ok((mut socket, head)) = authenticate_private_request(socket, verify_peer).await else {
                        continue;
                    };
                    // Complete an admitted create before draining; cancelling
                    // it could strand a worker with a live owned Chromium.
                    receiver.dispatch(&mut socket, &head, launch.clone()).await;
                }
            }
        }
    }
    drop(listener);
    receiver.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::{is_reserved, operation, Operation};

    #[cfg(target_os = "linux")]
    struct FixtureDir(std::path::PathBuf);

    #[cfg(target_os = "linux")]
    impl FixtureDir {
        fn new() -> Self {
            use std::os::unix::fs::DirBuilderExt;
            let path = std::env::temp_dir().join(format!("baker-ingress-{}", uuid::Uuid::new_v4()));
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .unwrap();
            Self(path)
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for FixtureDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn baker_ingress_dispatches_verified_create_and_closes_exact_generation() {
        verify_create_and_drain(false).await;
        verify_create_and_drain(true).await;
    }

    #[cfg(target_os = "linux")]
    async fn verify_create_and_drain(signal: bool) {
        use std::os::unix::fs::DirBuilderExt;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let fixture = FixtureDir::new();
        let fence = std::sync::Arc::new(super::DispatchFence::default());
        let receiver_fence = fence.clone();
        let runtime_dir = fixture.0.join("proxy-runtime");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&runtime_dir)
            .unwrap();
        let published_dir = runtime_dir.clone();
        let socket_path = runtime_dir.join(super::SOCKET_LEAF);
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let (closed, did_close) = std::sync::mpsc::channel();
        let fixture_home = fixture.0.join("home");
        let release = fixture_home.join(".local/share/chromiumQ/fixture");
        let binary = release.join("chrome-linux/chrome");
        std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
        std::fs::write(&binary, b"fake browser").unwrap();
        std::fs::write(release.join("manifest.release.json"), b"fake manifest").unwrap();
        let expected_executable = binary.clone();
        let pin = super::ReleasePin {
            name: "fixture",
            manifest_sha256: "1b35fae32236c62c97081de86a71ebdc077a05ac43cbbe340d698b9fd7452539",
            executable_sha256: "cd3a60892925a281bcd654bb488113e1f7e0b37f331758cefabfef00f0a0268b",
        };

        fn synthetic_peer(_: &tokio::net::UnixStream) -> super::PeerVerification<'_> {
            Box::pin(std::future::ready(true))
        }

        let receiver = tokio::spawn(async move {
            super::serve_receiver(
                runtime_dir,
                stopped,
                &receiver_fence,
                synthetic_peer,
                move |id| {
                    let closed = closed.clone();
                    super::launch_verified_generation(
                        &fixture_home,
                        &pin,
                        id,
                        |config, sandbox, profile| {
                            assert_eq!(config.executable_path.as_deref(), binary.to_str());
                            assert!(sandbox);
                            assert_eq!(profile.name, "Baker");
                            assert_eq!(
                                std::path::Path::new(&profile.user_data_dir),
                                fixture_home
                                    .join(".agent-browser/baker-dedicated")
                                    .join(&profile.id)
                            );
                            let captures = std::sync::atomic::AtomicUsize::new(0);
                            Ok(super::OwnedBrowser {
                                close: Box::new(move || {
                                    closed.send(profile.id).unwrap();
                                    Ok(())
                                }),
                                view: std::sync::Arc::new(move || {
                                    match captures
                                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                                    {
                                        0 => super::BakerCapture::Starting,
                                        1 => super::BakerCapture::Ready {
                                            width: 960,
                                            height: 600,
                                            jpeg: "/9j/2Q==".into(),
                                            captured_at_ms: 42,
                                        },
                                        2 => super::BakerCapture::Closed,
                                        _ => panic!("Unrecognized generation reached capture"),
                                    }
                                }),
                            })
                        },
                    )
                },
            )
            .await;
        });

        let connect = || async {
            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                loop {
                    if let Ok(socket) = tokio::net::UnixStream::connect(&socket_path).await {
                        break socket;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap()
        };
        let mut proxy = connect().await;
        proxy
            .write_all(b"POST /api/baker/chromiumq/sessions HTTP/1.1\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
        let mut response = String::new();
        proxy.read_to_string(&mut response).await.unwrap();
        let (headers, body) = response.split_once("\r\n\r\n").unwrap();
        assert!(headers.starts_with("HTTP/1.1 201 Created"));
        let body: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(body["owner"], "Baker");
        assert_eq!(body["sandbox"], "required");
        assert_eq!(body["durability"], "process_local");
        assert_eq!(body["artifact_path"], expected_executable.to_str().unwrap());
        assert_eq!(
            body["release_sha256"],
            "1b35fae32236c62c97081de86a71ebdc077a05ac43cbbe340d698b9fd7452539"
        );
        let id = body["generation_id"].as_str().unwrap();
        assert_eq!(id.len(), 32);
        assert!(fence.ordinary_cdp().await.is_none());

        for (generation, expected_state) in [
            ("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", None),
            (id, Some("starting")),
            ("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", None),
            (id, Some("ready")),
            (id, Some("closed")),
        ] {
            if !signal && expected_state == Some("ready") {
                // Simulate a full proxy stop removing its runtime directory.
                // Fresh connections before this point used the original publication.
                std::fs::rename(&published_dir, fixture.0.join("retired-runtime")).unwrap();
                std::fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&published_dir)
                    .unwrap();
            }
            let mut socket = connect().await;
            let request =
                format!("GET /api/baker/chromiumq/sessions/{generation}/view HTTP/1.1\r\n\r\n");
            socket.write_all(request.as_bytes()).await.unwrap();
            let mut response = String::new();
            socket.read_to_string(&mut response).await.unwrap();
            let (headers, body) = response.split_once("\r\n\r\n").unwrap();
            assert!(headers.contains("Cache-Control: no-store"));
            if let Some(expected_state) = expected_state {
                assert!(headers.starts_with("HTTP/1.1 200 OK"), "{headers}");
                let (width, height, frame) = if expected_state == "ready" {
                    (
                        960,
                        600,
                        serde_json::json!({"mime": "image/jpeg", "data": "/9j/2Q==", "captured_at_ms": 42}),
                    )
                } else {
                    (0, 0, serde_json::Value::Null)
                };
                let view: serde_json::Value = serde_json::from_str(body).unwrap();
                assert_eq!(
                    view,
                    serde_json::json!({
                        "generation": id, "state": expected_state,
                        "viewport": {"width": width, "height": height}, "frame": frame
                    })
                );
            } else {
                assert_eq!(response.as_bytes(), b"HTTP/1.1 404 Not Found\r\nCache-Control: no-store\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            }
        }

        let stop_event = |ready: bool| async move {
            if !ready {
                std::future::pending::<()>().await;
            }
        };
        super::drain_receiver(stop_event(!signal), stop_event(signal), stop, receiver).await;
        assert_eq!(did_close.try_recv().unwrap(), id);
        assert!(fence.ordinary_cdp().await.is_some());
        assert!(!socket_path.exists());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn baker_ingress_refuses_foreign_selector_without_launch_or_registration() {
        use tokio::io::AsyncReadExt;
        let fence = super::DispatchFence::default();
        let mut receiver = super::CreateReceiver::new(&fence);
        for head in [
            b"POST /api/baker/chromiumq/sessions?selector=session:dots-cli HTTP/1.1\r\n\r\n"
                .as_slice(),
            b"POST /api/baker/chromiumq/sessions HTTP/1.1\r\nContent-Length: 31\r\n\r\n",
            b"POST /api/baker/chromiumq/sessions HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n",
        ] {
            let (mut proxy, mut socket) = tokio::io::duplex(2048);
            receiver
                .dispatch(&mut socket, head, |_| {
                    panic!("foreign selector reached launch")
                })
                .await;
            drop(socket);
            let mut response = Vec::new();
            proxy.read_to_end(&mut response).await.unwrap();
            assert_eq!(response, super::HTTP_REFUSED);
            assert!(fence.ordinary_cdp().await.is_some());
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn baker_ingress_before_launch_failure_reopens_dispatch_and_allows_retry() {
        let fence = super::DispatchFence::default();
        let mut receiver = super::CreateReceiver::new(&fence);
        let head = b"POST /api/baker/chromiumq/sessions HTTP/1.1\r\n\r\n";
        let (_proxy, mut socket) = tokio::io::duplex(2048);

        receiver
            .dispatch(&mut socket, head, |_| Err(super::LaunchError::BeforeLaunch))
            .await;
        assert!(
            fence.ordinary_cdp().await.is_some(),
            "preflight left CDP fenced"
        );

        let (retried, retry) = std::sync::mpsc::channel();
        receiver
            .dispatch(&mut socket, head, move |_| {
                retried.send(()).unwrap();
                Err(super::LaunchError::BeforeLaunch)
            })
            .await;
        retry
            .try_recv()
            .expect("retry did not reach launch preflight");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn baker_ingress_fences_pending_launch_and_unknown_outcome() {
        let fence = super::DispatchFence::default();
        let mut receiver = super::CreateReceiver::new(&fence);
        let head = b"POST /api/baker/chromiumq/sessions HTTP/1.1\r\n\r\n";
        let (_proxy, mut socket) = tokio::io::duplex(2048);

        let ordinary = fence.ordinary_cdp().await.unwrap();
        receiver
            .dispatch(&mut socket, head, |_| {
                panic!("launch raced ordinary dispatch")
            })
            .await;
        drop(ordinary);

        let (started, launching) = tokio::sync::oneshot::channel();
        let (finish, finished) = std::sync::mpsc::channel();
        tokio::join!(
            receiver.dispatch(&mut socket, head, move |_| {
                started.send(()).unwrap();
                finished.recv().unwrap();
                Err(super::LaunchError::OutcomeUnknown)
            }),
            async {
                launching.await.unwrap();
                assert!(fence.ordinary_cdp().await.is_none());
                finish.send(()).unwrap();
            }
        );
        receiver.shutdown().await;
        assert!(fence.ordinary_cdp().await.is_none());
        receiver
            .dispatch(&mut socket, head, |_| panic!("unknown launch was retried"))
            .await;
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn baker_ingress_checks_exact_release_and_executable() {
        use sha2::{Digest, Sha256};
        let fixture = FixtureDir::new();
        let release = &fixture.0;
        let executable = release.join("chrome-linux/chrome");
        std::fs::create_dir(release.join("chrome-linux")).unwrap();
        std::fs::write(&executable, b"fixture binary").unwrap();
        std::fs::write(release.join("manifest.release.json"), b"fixture manifest").unwrap();
        let manifest_hash = format!("{:x}", Sha256::digest(b"fixture manifest"));
        let executable_hash = format!("{:x}", Sha256::digest(b"fixture binary"));
        assert_eq!(
            super::verify_release(release, &manifest_hash, &executable_hash).unwrap(),
            executable
        );
        assert!(super::verify_release(release, &executable_hash, &executable_hash).is_err());
        std::fs::write(&executable, b"changed binary").unwrap();
        assert!(super::verify_release(release, &manifest_hash, &executable_hash).is_err());
    }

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
        let directory =
            std::env::temp_dir().join(format!("baker-ingress-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        let fixture = Fixture(directory);
        let directory = fixture.0.as_path();
        let link = directory.join("alias");
        std::os::unix::fs::symlink(directory, &link).unwrap();
        assert!(super::bind_private_listener(&link).is_err());
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(super::bind_private_listener(directory).is_err());

        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700)).unwrap();
        let listener = super::bind_private_listener(directory).unwrap();
        let socket = directory.join(super::SOCKET_LEAF);
        assert!(std::fs::symlink_metadata(socket)
            .unwrap()
            .file_type()
            .is_socket());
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
        assert!(matches!(
            super::request_operation(head.as_bytes()),
            Some(Operation::Stream(_))
        ));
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
