//! Linux DEV transition startup. The operator's original drain remains the
//! authority. A process-local record only attests that this process is waiting.
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use socket2::{Domain, SockAddr, Socket, Type};
#[cfg(test)]
use tokio::net::TcpListener;
use tokio::net::UnixListener;

use crate::process_identity::{
    capture_process_identity, current_boot_epoch, RecordedProcessIdentity,
};
use crate::runtime_adoption::{runtime_admission_drain_path, RuntimeAdmissionDrain};
use crate::runtime_host::{RuntimeHostManifest, RuntimeLaneConfig};
use crate::runtime_host_ingress::{
    RuntimeHostIngressRegistry, RuntimeHostIngressRepository, RuntimeHostTopology,
};

use super::DEV_TRANSITION_ENV;
const DRAIN_SCHEMA: &str = "agent-browser.runtime-adoption.v1";
const REQUEST_SCHEMA: &str = "agent-browser.dev-retained-transition.v1";
const COMMITTED_DRAIN: &str = "released-drain.v2.json";
const MAX_RECORD_BYTES: u64 = 65_536;
const MAX_EVENT_BYTES: u64 = 1_048_576;
const POLL_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
struct FileIdentity {
    dev: u64,
    ino: u64,
}

#[derive(Debug, PartialEq, Eq)]
struct PrivateRecord {
    identity: FileIdentity,
    bytes: Vec<u8>,
}

impl PrivateRecord {
    fn read(path: &Path, limit: u64) -> io::Result<Option<Self>> {
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let meta = file.metadata()?;
        if !meta.is_file() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
            return Err(io::Error::other("record is not a private regular file"));
        }
        let mut bytes = Vec::new();
        file.take(limit + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > limit {
            return Err(io::Error::other("record exceeds its size limit"));
        }
        Ok(Some(Self {
            identity: FileIdentity {
                dev: meta.dev(),
                ino: meta.ino(),
            },
            bytes,
        }))
    }

    fn required(path: &Path) -> Result<Self, String> {
        Self::read(path, MAX_RECORD_BYTES)
            .map_err(|error| format!("passive startup record {}: {error}", path.display()))?
            .ok_or_else(|| format!("passive startup record absent: {}", path.display()))
    }
}

#[derive(Deserialize)]
struct DrainBinding {
    identity: FileIdentity,
    bytes: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Request {
    schema_version: String,
    transaction_id: String,
    candidate_generation_id: String,
    candidate_sha256: String,
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SelectedStart {
    pid: u32,
    start_token: String,
    executable_path: PathBuf,
    sha256: String,
    invocation_id: String,
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Successor {
    #[serde(flatten)]
    start: SelectedStart,
    socket_identity: String,
    host_id: String,
    socket_dir: PathBuf,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Event {
    state: String,
    successor: Option<Successor>,
    ingress_revision: Option<u64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Original<'a> {
    transaction_id: &'a str,
    candidate_generation_id: &'a str,
    drain_identity: &'a FileIdentity,
    drain_sha256: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Readiness<'a> {
    schema_version: &'static str,
    #[serde(flatten)]
    original: Original<'a>,
    boot_epoch: &'a str,
    successor: &'a Successor,
    stream_ports: BTreeMap<&'a str, u16>,
    control_socket_inode: String,
    stream_socket_inodes: BTreeMap<&'a str, String>,
}

pub(super) struct Startup {
    drain_path: PathBuf,
    directory: PathBuf,
    original: PrivateRecord,
    request: Request,
    lanes: Vec<(String, RuntimeLaneConfig)>,
}

impl Startup {
    pub(super) fn from_environment() -> Result<Option<(Self, SelectedStart)>, String> {
        let selected = match std::env::var(DEV_TRANSITION_ENV) {
            Ok(id) => Some(id),
            Err(std::env::VarError::NotPresent) => None,
            Err(error) => return Err(format!("{DEV_TRANSITION_ENV}: {error}")),
        };
        let managed_dev = crate::runtime_host::admission_enabled()
            && std::env::var("AGENT_BROWSER_RUNTIME_ENVIRONMENT").as_deref() == Ok("development");
        if !managed_dev {
            return if selected.is_some() {
                Err("passive startup requires a managed DEV host".into())
            } else {
                Ok(None)
            };
        }
        let Some(mut startup) = Self::load(runtime_admission_drain_path()?, selected.as_deref())?
        else {
            return Ok(None);
        };
        let actual_sha = super::file_sha256(Path::new("/proc/self/exe"))
            .map_err(|error| format!("passive startup executable: {error}"))?;
        if actual_sha != startup.request.candidate_sha256 {
            return Err("passive startup executable digest mismatch".into());
        }
        startup.lanes = crate::session_supervisor::runtime_host_supervised_lane_configs()?;
        let executable = std::env::current_exe().map_err(|error| error.to_string())?;
        let pid = std::process::id();
        let identity = capture_process_identity(pid, Some(&executable), None)
            .ok_or("passive startup process identity missing")?;
        let invocation_id = std::env::var("INVOCATION_ID")
            .map_err(|_| "passive startup systemd invocation missing")?;
        if invocation_id.len() != 32
            || !invocation_id.bytes().all(is_lower_hex)
            || invocation_id.bytes().all(|byte| byte == b'0')
        {
            return Err("passive startup systemd invocation invalid".into());
        }
        let start = SelectedStart {
            pid,
            start_token: identity.start_token,
            executable_path: executable,
            sha256: actual_sha,
            invocation_id,
        };
        Ok(Some((startup, start)))
    }

    fn load(drain_path: PathBuf, selected: Option<&str>) -> Result<Option<Self>, String> {
        let Some(original) = PrivateRecord::read(&drain_path, MAX_RECORD_BYTES)
            .map_err(|error| format!("passive startup admission drain: {error}"))?
        else {
            return if selected.is_some() {
                // The tag selects a single operator start. Even a committed
                // receipt cannot authorize another tagged invocation.
                Err("passive startup tag requires the original active drain; restart requires a tag-free unit".into())
            } else {
                Ok(None)
            };
        };
        let drain: RuntimeAdmissionDrain = serde_json::from_slice(&original.bytes)
            .map_err(|error| format!("passive startup admission drain: {error}"))?;
        let id = &drain.transaction_id;
        if !valid_id(id) || drain.schema_version != DRAIN_SCHEMA {
            return Err("passive startup admission drain identity invalid".into());
        }
        let directory = drain_path
            .parent()
            .ok_or("passive startup drain directory missing")?
            .join("dev-transitions")
            .join(id);
        if selected.is_none() && absent(&directory).map_err(|error| error.to_string())? {
            // Preserve the ordinary supervisor path for other adoption workflows.
            return Ok(None);
        }
        if selected != Some(id.as_str()) || drain.transaction_revision != 1 {
            return Err("passive startup requires the exact DEV transition selector".into());
        }
        let binding: DrainBinding = serde_json::from_slice(
            &PrivateRecord::required(&directory.join("drain-binding.json"))?.bytes,
        )
        .map_err(|error| format!("passive startup drain binding: {error}"))?;
        let request: Request = serde_json::from_slice(
            &PrivateRecord::required(&directory.join("request.json"))?.bytes,
        )
        .map_err(|error| format!("passive startup request: {error}"))?;
        if original.identity != binding.identity
            || original.bytes != binding.bytes.as_bytes()
            || request.schema_version != REQUEST_SCHEMA
            || request.transaction_id != *id
            || request.candidate_generation_id != drain.candidate_generation_id
            || !valid_sha256(&request.candidate_sha256)
            || !request
                .candidate_generation_id
                .ends_with(&format!("-{}", &request.candidate_sha256[..12]))
        {
            return Err("passive startup original drain binding mismatch".into());
        }
        Ok(Some(Self {
            drain_path,
            directory,
            original,
            request,
            lanes: Vec::new(),
        }))
    }

    fn original(&self) -> Original<'_> {
        Original {
            transaction_id: &self.request.transaction_id,
            candidate_generation_id: &self.request.candidate_generation_id,
            drain_identity: &self.original.identity,
            drain_sha256: format!("{:x}", Sha256::digest(&self.original.bytes)),
        }
    }

    /// A refused start must leave the current endpoint and its token alone.
    pub(super) fn prepare(
        &self,
        start: &SelectedStart,
        initial_session: &str,
        socket_path: &Path,
        publish_auth: impl FnOnce() -> Result<(), String>,
    ) -> Result<ReservedEndpoints, String> {
        self.claim_start(start)?;
        let streams = self.bind_streams(initial_session)?;
        let endpoints = ReservedEndpoints::bind(socket_path, streams)
            .map_err(|error| format!("passive startup control bind: {error}"))?;
        if PrivateRecord::required(&self.drain_path)? != self.original
            || !endpoints.owns_control_path()
        {
            return Err("passive startup endpoint or original drain changed".into());
        }
        publish_auth()?;
        Ok(endpoints)
    }

    fn claim_start(&self, start: &SelectedStart) -> Result<(), String> {
        let events = PrivateRecord::read(&self.directory.join("events.jsonl"), MAX_EVENT_BYTES)
            .map_err(|error| error.to_string())?
            .ok_or("passive startup original journal missing")?;
        let event = events
            .bytes
            .strip_suffix(b"\n")
            .and_then(|bytes| bytes.rsplit(|byte| *byte == b'\n').next())
            .and_then(|line| serde_json::from_slice::<Event>(line).ok());
        if event.is_none_or(|event| event.state != "SUCCESSOR_START_INTENT")
            || PrivateRecord::required(&self.drain_path)? != self.original
        {
            return Err("passive startup requires the exact current start intent".into());
        }
        #[derive(Serialize)]
        struct StartClaim<'a> {
            #[serde(rename = "schemaVersion")]
            schema_version: &'static str,
            #[serde(flatten)]
            original: Original<'a>,
            start: &'a SelectedStart,
        }
        write_new(
            &self.directory.join("successor-started.json"),
            &StartClaim {
                schema_version: "agent-browser.dev-selected-start.v1",
                original: self.original(),
                start,
            },
        )
        .map_err(|error| format!("passive startup once claim: {error}"))?;
        File::open(&self.directory)
            .and_then(|directory| directory.sync_all())
            .map_err(|error| format!("passive startup once claim: {error}"))
    }

    fn bind_streams(&self, initial_session: &str) -> Result<BTreeMap<String, Socket>, String> {
        if !self
            .lanes
            .iter()
            .any(|(session, _)| session == initial_session)
        {
            return Err("passive startup initial lane missing".into());
        }
        let mut listeners = BTreeMap::new();
        for (session, lane) in &self.lanes {
            let port = lane
                .stream_port
                .filter(|port| *port > 0)
                .ok_or("passive startup requires a configured stream port")?;
            let address = SockAddr::from(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port));
            let socket = bind_stream(Domain::IPV4, &address)
                .map_err(|error| format!("passive startup stream bind failed: {error}"))?;
            listeners.insert(session.clone(), socket);
        }
        Ok(listeners)
    }

    pub(super) async fn wait_for_release(
        &self,
        socket_dir: &Path,
        start: SelectedStart,
        identity: &RecordedProcessIdentity,
        manifest: &RuntimeHostManifest,
        endpoints: &ReservedEndpoints,
    ) -> Result<bool, String> {
        let boot_epoch = current_boot_epoch().ok_or("passive startup boot identity missing")?;
        let successor = Successor {
            start,
            socket_identity: manifest.socket_identity.clone(),
            host_id: manifest.host_id.clone(),
            socket_dir: socket_dir.to_path_buf(),
        };
        let socket = socket_dir.join("runtime-host.sock");
        if manifest.pid != successor.start.pid
            || identity.pid != successor.start.pid
            || identity.start_token != successor.start.start_token
            || identity.executable_path.as_deref().map(Path::new)
                != Some(&successor.start.executable_path)
            || !successor
                .start
                .start_token
                .starts_with(&format!("{boot_epoch}:"))
            || manifest.executable_generation != successor.start.sha256
            || successor.start.sha256 != self.request.candidate_sha256
            || !socket_matches(&socket, &successor.socket_identity)
            || !endpoints.owns_control_path()
            || PrivateRecord::required(&self.drain_path)? != self.original
        {
            return Err("passive startup current identity mismatch".into());
        }
        let readiness = Readiness {
            schema_version: "agent-browser.dev-passive-start.v2",
            original: self.original(),
            boot_epoch: &boot_epoch,
            successor: &successor,
            stream_ports: endpoints
                .stream_ports()
                .map_err(|error| error.to_string())?,
            control_socket_inode: socket_inode(
                endpoints
                    .control
                    .as_ref()
                    .ok_or("passive startup control socket missing")?,
            )
            .map_err(|error| error.to_string())?,
            stream_socket_inodes: endpoints
                .streams
                .iter()
                .map(|(lane, socket)| Ok((lane.as_str(), socket_inode(socket)?)))
                .collect::<io::Result<_>>()
                .map_err(|error| error.to_string())?,
        };
        let record = socket_dir.join(format!(
            "runtime-host.passive-start.{}.json",
            successor.start.pid
        ));
        let file = write_new(&record, &readiness)
            .map_err(|error| format!("passive startup readiness: {error}"))?;
        let ingress = RuntimeHostIngressRepository::default_path();
        let released = tokio::select! {
            _ = super::shutdown_signal() => false,
            () = self.await_release(&socket, &successor, &boot_epoch, &ingress) => true,
        };
        let written = file.metadata().map_err(|error| error.to_string())?;
        if fs::symlink_metadata(&record)
            .is_ok_and(|current| current.dev() == written.dev() && current.ino() == written.ino())
        {
            fs::remove_file(&record)
                .map_err(|error| format!("passive startup readiness cleanup: {error}"))?;
        }
        if released
            && crate::session_supervisor::runtime_host_supervised_lane_configs()? != self.lanes
        {
            return Err("passive startup supervised lanes changed".into());
        }
        Ok(released)
    }

    async fn await_release(
        &self,
        socket: &Path,
        successor: &Successor,
        boot_epoch: &str,
        ingress: &Path,
    ) {
        while !self
            .release_matches(socket, successor, boot_epoch, ingress)
            .unwrap_or(false)
        {
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    fn release_matches(
        &self,
        socket: &Path,
        successor: &Successor,
        boot_epoch: &str,
        ingress: &Path,
    ) -> io::Result<bool> {
        if !absent(&self.drain_path)? {
            return Ok(false);
        }
        let receipt_path = self.directory.join(COMMITTED_DRAIN);
        let receipt = PrivateRecord::read(&receipt_path, MAX_RECORD_BYTES)?;
        if receipt.as_ref() != Some(&self.original) {
            return Ok(false);
        }
        let Some(events) =
            PrivateRecord::read(&self.directory.join("events.jsonl"), MAX_EVENT_BYTES)?
        else {
            return Ok(false);
        };
        let Some(revision) = release_revision(&events.bytes, successor) else {
            return Ok(false);
        };
        let Some(ingress_record) = PrivateRecord::read(ingress, MAX_RECORD_BYTES)? else {
            return Ok(false);
        };
        let registry: RuntimeHostIngressRegistry = serde_json::from_slice(&ingress_record.bytes)?;
        let selected = registry.selected_backend();
        if registry.schema_version != "agent-browser.runtime-host-ingress.v1"
            || registry.revision != revision
            || registry.boot_epoch.as_deref() != Some(boot_epoch)
            || registry.active_transaction_id.is_some()
            || registry.candidate_backend().is_some()
            || registry.fallback_backend().is_some()
            || selected.topology != RuntimeHostTopology::SingleHost
            || selected.generation_id != self.request.candidate_generation_id
            || selected.pid != successor.start.pid
            || selected.binary_sha256 != successor.start.sha256
            || selected.host_id != successor.host_id
            || selected.socket_dir != successor.socket_dir
            || selected.socket_identity != successor.socket_identity
        {
            return Ok(false);
        }
        // The operator moves the original inode to the private final name in
        // one no-replace rename. Both directories must persist the move.
        let parent = self
            .drain_path
            .parent()
            .ok_or_else(|| io::Error::other("drain parent missing"))?;
        File::open(parent)?.sync_all()?;
        File::open(&self.directory)?.sync_all()?;
        Ok(absent(&self.drain_path)?
            && PrivateRecord::read(&receipt_path, MAX_RECORD_BYTES)?.as_ref()
                == Some(&self.original)
            && PrivateRecord::read(ingress, MAX_RECORD_BYTES)?.as_ref() == Some(&ingress_record)
            && socket_matches(socket, &successor.socket_identity))
    }
}

fn release_revision(bytes: &[u8], successor: &Successor) -> Option<u64> {
    let complete = bytes.iter().rposition(|byte| *byte == b'\n')?;
    let mut lines = bytes[..complete].rsplit(|byte| *byte == b'\n');
    let mut event: Event = serde_json::from_slice(lines.next()?).ok()?;
    if event.state == "PUBLISHED_OWNER_ADMISSION_REQUIRED" && complete == bytes.len() - 1 {
        event = serde_json::from_slice(lines.next()?).ok()?;
    }
    (event.state == "RELEASE_COMMIT_INTENT" && event.successor.as_ref() == Some(successor))
        .then_some(event.ingress_revision?)
        .filter(|revision| *revision > 1)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 96
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

fn write_new(path: &Path, value: &impl Serialize) -> io::Result<File> {
    let bytes = serde_json::to_vec(value)?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    Ok(file)
}

fn is_lower_hex(byte: u8) -> bool {
    byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
}

fn valid_sha256(sha: &str) -> bool {
    sha.len() == 64 && sha.bytes().all(is_lower_hex)
}

fn absent(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

fn socket_matches(path: &Path, identity: &str) -> bool {
    socket_path_identity(path).is_ok_and(|current| current == identity)
}

fn socket_path_identity(path: &Path) -> io::Result<String> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_socket() || meta.uid() != unsafe { libc::geteuid() } {
        return Err(io::Error::other("control socket ownership mismatch"));
    }
    Ok(format!("unix:{}:{}", meta.dev(), meta.ino()))
}

fn bind_stream(domain: Domain, address: &SockAddr) -> io::Result<Socket> {
    let socket = Socket::new(domain, Type::STREAM, None)?;
    socket.set_nonblocking(true)?;
    socket.bind(address)?;
    Ok(socket)
}

fn socket_inode(socket: &impl AsRawFd) -> io::Result<String> {
    Ok(
        fs::metadata(format!("/proc/self/fd/{}", socket.as_raw_fd()))?
            .ino()
            .to_string(),
    )
}

/// Kernel-bound descriptors without accept queues. A request begun while the
/// drain is held cannot carry into the released listener epoch.
pub(super) struct ReservedEndpoints {
    control: Option<Socket>,
    streams: BTreeMap<String, Socket>,
    control_path: PathBuf,
    control_identity: String,
}

impl ReservedEndpoints {
    fn bind(control_path: &Path, streams: BTreeMap<String, Socket>) -> io::Result<Self> {
        let parent = control_path
            .parent()
            .ok_or_else(|| io::Error::other("control socket parent missing"))?;
        if absent(parent)? {
            fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(parent)?;
        }
        let parent_meta = fs::symlink_metadata(parent)?;
        if !parent_meta.is_dir()
            || parent_meta.uid() != unsafe { libc::geteuid() }
            || parent_meta.mode() & 0o077 != 0
        {
            return Err(io::Error::other("control socket directory is not private"));
        }
        let socket = bind_stream(Domain::UNIX, &SockAddr::unix(control_path)?)?;
        let endpoints = Self {
            control: Some(socket),
            streams,
            control_path: control_path.to_path_buf(),
            control_identity: socket_path_identity(control_path)?,
        };
        fs::set_permissions(control_path, fs::Permissions::from_mode(0o600))?;
        Ok(endpoints)
    }

    fn owns_control_path(&self) -> bool {
        socket_matches(&self.control_path, &self.control_identity)
    }

    fn stream_ports(&self) -> io::Result<BTreeMap<&str, u16>> {
        self.streams
            .iter()
            .map(|(lane, socket)| {
                let port = socket
                    .local_addr()?
                    .as_socket_ipv4()
                    .filter(|address| *address.ip() == Ipv4Addr::LOCALHOST)
                    .ok_or_else(|| {
                        io::Error::other("passive stream is not bound to IPv4 loopback")
                    })?
                    .port();
                Ok((lane.as_str(), port))
            })
            .collect()
    }

    pub(super) async fn activate(
        &mut self,
    ) -> io::Result<(UnixListener, BTreeMap<String, tokio::net::TcpListener>)> {
        if !self.owns_control_path() {
            return Err(io::Error::other("passive startup control path changed"));
        }
        let control = self
            .control
            .take()
            .ok_or_else(|| io::Error::other("control socket already activated"))?;
        // No listen call is reachable before the original durable release.
        let mut streams = BTreeMap::new();
        for (lane, socket) in std::mem::take(&mut self.streams) {
            let listener = super::StreamServer::listen_reserved_after_retirement(socket).await?;
            streams.insert(lane, listener);
        }
        // Relay retirement can suspend activation after the initial check.
        if !self.owns_control_path() {
            return Err(io::Error::other("passive startup control path changed"));
        }
        control.listen(1024)?;
        let control = std::os::unix::net::UnixListener::from(OwnedFd::from(control));
        Ok((UnixListener::from_std(control)?, streams))
    }
}

impl Drop for ReservedEndpoints {
    fn drop(&mut self) {
        if self.owns_control_path() {
            let _ = fs::remove_file(&self.control_path);
        }
    }
}

pub(super) fn require<T>(result: Result<T, String>) -> T {
    result.unwrap_or_else(|error| {
        eprintln!("{error}");
        std::process::exit(1);
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpStream, UnixStream};

    const TRANSACTION: &str = "fixture-transition";
    const BOOT: &str = "linux:fixture";

    struct Fixture {
        root: PathBuf,
        startup: Startup,
        successor: Successor,
        socket: PathBuf,
        ingress: PathBuf,
    }

    impl Fixture {
        fn new() -> (Self, ReservedEndpoints) {
            let root = std::env::temp_dir().join(format!("ab-passive-{}", uuid::Uuid::new_v4()));
            let adoption = root.join("runtime-adoption");
            let directory = adoption.join("dev-transitions").join(TRANSACTION);
            fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(&directory)
                .unwrap();
            let drain_path = adoption.join("admission-drain.json");
            let sha = "a".repeat(64);
            let generation = format!("fixture-{}", &sha[..12]);
            write_new(&drain_path, &json!({
                "schemaVersion": DRAIN_SCHEMA, "transactionId": TRANSACTION,
                "candidateGenerationId": generation, "transactionRevision": 1, "recordedAt": "fixture",
            })).unwrap();
            let original = PrivateRecord::required(&drain_path).unwrap();
            write_new(&directory.join("drain-binding.json"), &json!({
                "identity": original.identity, "bytes": std::str::from_utf8(&original.bytes).unwrap(),
            })).unwrap();
            write_new(
                &directory.join("request.json"),
                &json!({
                    "schemaVersion": REQUEST_SCHEMA, "transactionId": TRANSACTION,
                    "candidateGenerationId": generation, "candidateSha256": sha,
                }),
            )
            .unwrap();
            let startup = Startup::load(drain_path, Some(TRANSACTION))
                .unwrap()
                .unwrap();
            let socket = root.join("runtime-host.sock");
            let listener = ReservedEndpoints::bind(&socket, BTreeMap::new()).unwrap();
            let meta = fs::symlink_metadata(&socket).unwrap();
            let successor = Successor {
                start: SelectedStart {
                    pid: 42,
                    start_token: format!("{BOOT}:13"),
                    executable_path: root.join("agent-browser"),
                    sha256: sha,
                    invocation_id: "a".repeat(32),
                },
                socket_identity: format!("unix:{}:{}", meta.dev(), meta.ino()),
                host_id: "runtime-host:42".into(),
                socket_dir: root.clone(),
            };
            let ingress = root.join("ingress.json");
            (
                Self {
                    root,
                    startup,
                    successor,
                    socket,
                    ingress,
                },
                listener,
            )
        }

        fn events(&self, bytes: &[u8]) {
            let mut file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(self.startup.directory.join("events.jsonl"))
                .unwrap();
            file.write_all(bytes).unwrap();
            file.sync_all().unwrap();
        }

        fn commit_intent(&self, successor: &Successor, final_bytes: &str) {
            self.events(format!("{}\n{final_bytes}", json!({
                "state": "RELEASE_COMMIT_INTENT", "successor": successor, "ingressRevision": 2,
            })).as_bytes());
        }

        fn publish_ingress(&self, revision: u64) {
            let _ = fs::remove_file(&self.ingress);
            write_new(
                &self.ingress,
                &json!({
                    "schemaVersion": "agent-browser.runtime-host-ingress.v1", "revision": revision,
                    "bootEpoch": BOOT, "activeTransactionId": null,
                    "candidateBackend": null, "fallbackBackend": null,
                    "selectedBackend": {
                        "topology": "single_host",
                        "generationId": self.startup.request.candidate_generation_id,
                        "socketDir": self.root, "binarySha256": self.successor.start.sha256,
                        "hostId": self.successor.host_id, "pid": self.successor.start.pid,
                        "socketIdentity": self.successor.socket_identity,
                    },
                }),
            )
            .unwrap();
        }

        fn move_drain(&self) {
            fs::rename(
                &self.startup.drain_path,
                self.startup.directory.join(COMMITTED_DRAIN),
            )
            .unwrap();
        }

        fn released(&self) -> bool {
            self.startup
                .release_matches(&self.socket, &self.successor, BOOT, &self.ingress)
                .unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[tokio::test]
    async fn passive_start_pins_one_invocation_before_readiness() {
        let (fixture, _socket) = Fixture::new();
        let start = &fixture.successor.start;
        let drain = &fixture.startup.drain_path;
        assert!(Startup::load(drain.clone(), None).is_err());
        assert!(Startup::load(drain.clone(), Some("different")).is_err());
        assert!(fixture.startup.claim_start(start).is_err());

        fixture.events(b"{\"state\":\"SUCCESSOR_START_INTENT\"}\n");
        fixture.startup.claim_start(start).unwrap();
        let claim_path = fixture.startup.directory.join("successor-started.json");
        let original_claim = PrivateRecord::required(&claim_path).unwrap();
        let mut replacement: SelectedStart =
            serde_json::from_value(serde_json::to_value(start).unwrap()).unwrap();
        replacement.pid += 1;
        replacement.invocation_id = "b".repeat(32);
        assert!(fixture.startup.claim_start(&replacement).is_err());
        assert_eq!(
            PrivateRecord::required(&claim_path).unwrap(),
            original_claim
        );

        fixture.move_drain();
        assert!(Startup::load(drain.clone(), Some(TRANSACTION)).is_err());
        assert!(Startup::load(drain.clone(), None).unwrap().is_none());
    }

    fn set_stream(fixture: &mut Fixture, lane: &str, port: u16) {
        fixture.startup.lanes.push((
            lane.to_string(),
            RuntimeLaneConfig {
                stream_port: Some(port),
                ..Default::default()
            },
        ));
    }

    #[tokio::test]
    async fn passive_start_rejected_replacement_cannot_overwrite_token() {
        let (mut fixture, _socket) = Fixture::new();
        let port = TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        set_stream(&mut fixture, "selected", port);
        let start = &fixture.successor.start;
        let path = fixture.root.join("runtime-host.token");
        let control = fixture.root.join("selected.sock");
        fixture.events(b"{\"state\":\"SUCCESSOR_START_INTENT\"}\n");
        let endpoints = fixture
            .startup
            .prepare(start, "selected", &control, || {
                fs::write(&path, b"fixture-original").map_err(|error| error.to_string())
            })
            .unwrap();
        drop(endpoints);
        let mut replacement: SelectedStart =
            serde_json::from_value(serde_json::to_value(start).unwrap()).unwrap();
        replacement.pid += 1;
        replacement.invocation_id = "b".repeat(32);
        let result = fixture
            .startup
            .prepare(&replacement, "selected", &control, || {
                fs::write(&path, b"fixture-replacement").map_err(|error| error.to_string())
            });
        assert!(matches!(result, Err(error) if error.contains("once claim")));
        assert_eq!(fs::read(&path).unwrap(), b"fixture-original");
        assert!(absent(&control).unwrap());
    }

    #[tokio::test]
    async fn passive_start_endpoint_conflicts_leave_original_metadata_untouched() {
        for conflict in ["control", "stream"] {
            let (mut fixture, _control) = Fixture::new();
            let busy = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let port = busy.local_addr().unwrap().port();
            set_stream(&mut fixture, "selected", port);
            let control = if conflict == "control" {
                drop(busy);
                fixture.socket.clone()
            } else {
                fixture.root.join("selected.sock")
            };
            let token = fixture.root.join("runtime-host.token");
            let pid = fixture.root.join("runtime-host.pid");
            fs::write(&token, b"original-token").unwrap();
            fs::write(&pid, b"original-pid").unwrap();
            fixture.events(b"{\"state\":\"SUCCESSOR_START_INTENT\"}\n");
            let result =
                fixture
                    .startup
                    .prepare(&fixture.successor.start, "selected", &control, || {
                        fs::write(&token, b"replacement-token").map_err(|error| error.to_string())
                    });
            assert!(matches!(result, Err(error) if error.contains(&format!("{conflict} bind"))));
            assert_eq!(fs::read(&token).unwrap(), b"original-token");
            assert_eq!(fs::read(&pid).unwrap(), b"original-pid");
            assert!(socket_matches(
                &fixture.socket,
                &fixture.successor.socket_identity
            ));
            if conflict == "stream" {
                assert!(absent(&control).unwrap());
            }
        }
    }

    #[tokio::test]
    async fn passive_start_refuses_foreign_removal_and_mismatched_release() {
        let (fixture, _socket) = Fixture::new();
        let old_archive = fixture.startup.directory.join("released-drain.json");
        fs::hard_link(&fixture.startup.drain_path, &old_archive).unwrap();
        fixture.commit_intent(&fixture.successor, "");
        fixture.publish_ingress(2);
        assert!(!fixture.released(), "live marker wins");
        fs::remove_file(&fixture.startup.drain_path).unwrap();
        assert!(
            !fixture.released(),
            "old pre-link plus foreign removal is ambiguous"
        );

        let archive = fixture.startup.directory.join(COMMITTED_DRAIN);
        fs::copy(&old_archive, &archive).unwrap();
        assert!(
            !fixture.released(),
            "equal bytes without original inode do not commit release"
        );
        fs::remove_file(&archive).unwrap();
        fs::rename(&old_archive, &fixture.startup.drain_path).unwrap();
        fixture.move_drain();

        let mut wrong: Successor =
            serde_json::from_value(serde_json::to_value(&fixture.successor).unwrap()).unwrap();
        wrong.start.invocation_id = "b".repeat(32);
        fixture.commit_intent(&wrong, "");
        assert!(
            !fixture.released(),
            "release must name this original invocation"
        );
        fixture.commit_intent(&fixture.successor, "{\"state\":\"PUBLISHED_OWNER_");
        fixture.publish_ingress(3);
        assert!(!fixture.released(), "selected ingress revision changed");
        fixture.publish_ingress(2);
        assert!(
            fixture.released(),
            "committed move survives a torn final append"
        );
        assert!(matches!(
            Startup::load(fixture.startup.drain_path.clone(), Some(TRANSACTION)),
            Err(error) if error.contains("tag-free unit")
        ));
        assert!(Startup::load(fixture.startup.drain_path.clone(), None)
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn passive_start_refuses_control_displacement_during_retirement() {
        use std::future::{poll_fn, Future};
        use std::task::Poll;

        let (fixture, mut endpoints) = Fixture::new();
        let address = std::net::SocketAddr::from(([127, 0, 0, 1], 0));
        let stream = bind_stream(Domain::IPV4, &address.into()).unwrap();
        let port = stream
            .local_addr()
            .unwrap()
            .as_socket_ipv4()
            .unwrap()
            .port();
        endpoints.streams.insert("fixture".to_owned(), stream);

        let mut activation = Box::pin(endpoints.activate());
        super::super::StreamServer::hold_retirement_for_fixture(port, async {
            poll_fn(|cx| {
                assert!(activation.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            fs::rename(&fixture.socket, fixture.root.join("original.sock")).unwrap();
            fs::write(&fixture.socket, b"replacement fixture").unwrap();
        })
        .await;

        let outcome = activation.await;
        assert!(
            matches!(outcome, Err(error) if error.to_string() == "passive startup control path changed")
        );
        drop(endpoints);
        assert_eq!(fs::read(&fixture.socket).unwrap(), b"replacement fixture");
    }

    #[tokio::test]
    async fn passive_start_rejects_connections_until_release_then_reuses_descriptors() {
        let (mut fixture, mut endpoints) = Fixture::new();
        let reservations = [
            TcpListener::bind(("127.0.0.1", 0)).await.unwrap(),
            TcpListener::bind(("127.0.0.1", 0)).await.unwrap(),
        ];
        let initial_port = reservations[0].local_addr().unwrap().port();
        let preload_port = reservations[1].local_addr().unwrap().port();
        drop(reservations);
        set_stream(&mut fixture, "initial", initial_port);
        set_stream(&mut fixture, "preloaded", preload_port);
        endpoints.streams = fixture.startup.bind_streams("initial").unwrap();
        let control_inode = socket_inode(endpoints.control.as_ref().unwrap()).unwrap();
        let initial_inode = socket_inode(&endpoints.streams["initial"]).unwrap();
        let preload_inode = socket_inode(&endpoints.streams["preloaded"]).unwrap();

        let (activated_tx, mut activated) = tokio::sync::oneshot::channel();
        let (responses_tx, responses) = tokio::sync::oneshot::channel();
        let waiting = &fixture;
        let startup = async move {
            waiting
                .startup
                .await_release(&waiting.socket, &waiting.successor, BOOT, &waiting.ingress)
                .await;
            let (unix, streams) = endpoints.activate().await.unwrap();
            assert_eq!(socket_inode(&unix).unwrap(), control_inode);
            assert_eq!(socket_inode(&streams["initial"]).unwrap(), initial_inode);
            assert_eq!(socket_inode(&streams["preloaded"]).unwrap(), preload_inode);
            super::super::StreamServer::with_prebound_startup_streams(streams, async move {
                let (initial, _) = super::super::StreamServer::start_without_client(
                    initial_port,
                    "initial".into(),
                    false,
                )
                .await
                .unwrap();
                let (preload, _) = super::super::StreamServer::start_without_client(
                    preload_port,
                    "preloaded".into(),
                    false,
                )
                .await
                .unwrap();
                assert_eq!(initial.port(), initial_port);
                assert_eq!(preload.port(), preload_port);
                let _ = activated_tx.send(());
                let (mut stream, _) = unix.accept().await.unwrap();
                let mut request = [0; 5];
                stream.read_exact(&mut request).await.unwrap();
                assert_eq!(&request, b"fresh");
                stream.write_all(b"released").await.unwrap();
                responses.await.unwrap();
                initial.shutdown().await;
                preload.shutdown().await;
            })
            .await;
        };
        let operator = async {
            assert!(matches!(UnixStream::connect(&fixture.socket).await,
                Err(error) if error.kind() == io::ErrorKind::ConnectionRefused));
            for port in [initial_port, preload_port] {
                assert!(matches!(TcpStream::connect(("127.0.0.1", port)).await,
                    Err(error) if error.kind() == io::ErrorKind::ConnectionRefused));
            }
            assert!(activated.try_recv().is_err());
            fixture.publish_ingress(2);
            fixture.commit_intent(&fixture.successor, "");
            fixture.move_drain();
            activated.await.unwrap();
            let mut native = UnixStream::connect(&fixture.socket).await.unwrap();
            native.write_all(b"fresh").await.unwrap();
            let mut reply = [0; 8];
            native.read_exact(&mut reply).await.unwrap();
            assert_eq!(&reply, b"released");
            for port in [initial_port, preload_port] {
                let mut client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
                client
                    .write_all(
                        b"OPTIONS / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                    )
                    .await
                    .unwrap();
                let mut response = [0; 12];
                client.read_exact(&mut response).await.unwrap();
                assert_eq!(&response, b"HTTP/1.1 204");
            }
            responses_tx.send(()).unwrap();
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(startup, operator)
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn passive_start_requires_exact_stream_mapping_and_preserves_normal_start() {
        let (mut fixture, mut endpoints) = Fixture::new();
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        fixture.startup.lanes = vec![(
            "selected".into(),
            RuntimeLaneConfig {
                stream_port: Some(port),
                ..Default::default()
            },
        )];
        assert!(fixture.startup.bind_streams("wrong").is_err());
        assert!(
            fixture.startup.bind_streams("selected").is_err(),
            "no fallback port"
        );
        drop(listener);
        endpoints.streams = fixture.startup.bind_streams("selected").unwrap();
        let (_control, listeners) = endpoints.activate().await.unwrap();
        super::super::StreamServer::with_prebound_startup_streams(
            listeners,
            async {
                let mismatched = super::super::StreamServer::start_without_client(port, "wrong".into(), true).await;
                assert!(matches!(mismatched, Err(error) if error == "runtime_host_passive_stream_binding_changed"));
            }
        ).await;
        let (server, _) =
            super::super::StreamServer::start_without_client(0, "ordinary".into(), true)
                .await
                .unwrap();
        assert!(server.port() > 0);
        server.shutdown().await;
    }
}
