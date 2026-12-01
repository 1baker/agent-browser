//! Control readiness for the isolated ordinary-host provisioning path.

use crate::native::stream::StreamServer;
use crate::runtime_host::RUNTIME_HOST_ENDPOINT_KEY;
use crate::runtime_host_ingress::{
    RuntimeHostBackend, RuntimeHostIngressRegistry, RuntimeHostIngressRepository,
    RuntimeHostTopology,
};
use std::fs;
use std::io::{ErrorKind, Read};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::time::{timeout_at, Instant};

const MAX_CONTROL_REPLY: usize = 128;
const MAX_TCP_TABLE: u64 = 256 * 1024;
const MAX_OWNER_FDS: usize = 8192;

fn is_sha256(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|digit| matches!(digit, b'0'..=b'9' | b'a'..=b'f'))
}

fn ordinary_unit_stem(name: &str) -> Result<&str, &'static str> {
    let stem = name
        .strip_suffix(".service")
        .ok_or("ordinary_unit_name_invalid")?;
    let label = stem
        .strip_prefix("agent-browser-ordinary-")
        .ok_or("ordinary_unit_name_invalid")?;
    if label.is_empty()
        || label.len() > 64
        || !label
            .bytes()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == b'-')
    {
        return Err("ordinary_unit_name_invalid");
    }
    Ok(stem)
}

fn ordinary_namespace(unit: &str, uid: u32) -> Result<PathBuf, &'static str> {
    Ok(PathBuf::from(format!(
        "/run/user/{uid}/{}",
        ordinary_unit_stem(unit)?
    )))
}

fn ordinary_startup_path(path: &Path) -> Result<&str, &'static str> {
    let path = path
        .to_str()
        .ok_or("ordinary_startup_capsule_path_invalid")?;
    if !path.starts_with('/')
        || path.chars().any(char::is_control)
        || path[1..]
            .split('/')
            .any(|part| matches!(part, "" | "." | ".."))
    {
        return Err("ordinary_startup_capsule_path_invalid");
    }
    Ok(path)
}

/// Produce the exact owner-reviewed fragment without installing or starting it.
/// This unit has no enable target and must only run as a selected operation.
fn render_ordinary_unit(
    executable: &Path,
    unit: &str,
    uid: u32,
    capsule_sha256: &str,
) -> Result<String, &'static str> {
    let executable = ordinary_startup_path(executable)?;
    if !is_sha256(capsule_sha256) || executable.contains('$') {
        return Err("ordinary_startup_unit_arguments_invalid");
    }
    let capsule = ordinary_namespace(unit, uid)?.join("startup.json");
    let capsule = super::systemd_quote(ordinary_startup_path(&capsule)?);
    let executable = super::systemd_quote(executable);
    Ok(format!(concat!(
        "[Unit]\nDescription=Agent Browser isolated ordinary runtime host\n\n",
        "[Service]\nType=exec\n",
        "ExecStart={0} session supervisor run-ordinary-host {1} {2} {3}\n",
        "Restart=no\nKillMode=process\nMemoryHigh=25%\nMemoryMax=infinity\n",
        "NoNewPrivileges=true\nPrivateTmp=false\n",
        "StateDirectory=agent-browser/runtime-tmp/%N/tmp agent-browser/runtime-tmp/%N/var-tmp\n",
        "StateDirectoryMode=0700\n",
        "BindPaths=%S/agent-browser/runtime-tmp/%N/tmp:/tmp %S/agent-browser/runtime-tmp/%N/var-tmp:/var/tmp\n",
    ), executable, unit, capsule, capsule_sha256))
}

/// The exact argument shape emitted by the ordinary unit renderer. This is
/// an input selector, so the bound manager/process proof must follow loading.
struct OrdinaryLaunch<'a> {
    unit: &'a str,
    namespace: PathBuf,
    capsule_sha256: &'a str,
    uid: u32,
}

impl<'a> OrdinaryLaunch<'a> {
    fn parse(args: &'a [String], uid: u32) -> Result<Self, &'static str> {
        let [unit, capsule, capsule_sha256] = args else {
            return Err("ordinary_startup_unit_arguments_invalid");
        };
        let namespace = ordinary_namespace(unit, uid)?;
        if Path::new(capsule).as_os_str() != namespace.join("startup.json").as_os_str()
            || !is_sha256(capsule_sha256)
        {
            return Err("ordinary_startup_unit_arguments_invalid");
        }
        Ok(Self {
            unit,
            namespace,
            capsule_sha256,
            uid,
        })
    }

    /// Load pinned inputs from fixed names in this unit's private directory.
    /// No file here can choose a different namespace or add a lane.
    fn load_inputs(
        &self,
    ) -> Result<(OrdinaryStartupCapsule, super::SessionSupervisorManifest), &'static str> {
        let read = |filename, digest| {
            read_pinned_startup_file(&self.namespace, filename, self.uid, digest)
        };
        let capsule = OrdinaryStartupCapsule::decode(
            &read("startup.json", self.capsule_sha256)?,
            self.uid,
            self.unit,
        )?;
        let lane = capsule.verify_lane(&read("lane.json", &capsule.lane_manifest_sha256)?)?;
        capsule.verify_artifact(
            &read(
                "candidate-manifest.json",
                &capsule.candidate_manifest_sha256,
            )?,
            &read(
                "executable-input-closure.json",
                &capsule.executable_closure_sha256,
            )?,
            &read("sealed-artifact.json", &capsule.artifact_seal_sha256)?,
        )?;
        Ok((capsule, lane))
    }

    /// Bind the loaded inputs to the actual ordinary manager invocation. The
    /// environment supplies only the expected identifier for manager readback.
    async fn qualify_entry(
        &self,
        deadline: Instant,
    ) -> Result<QualifiedOrdinaryStartup, &'static str> {
        let invocation =
            std::env::var("INVOCATION_ID").map_err(|_| "ordinary_unit_invocation_unavailable")?;
        let (capsule, lane) = self.load_inputs()?;
        let unit = OrdinaryUnitPin::new(
            self.unit.to_string(),
            capsule.unit_fragment.clone(),
            invocation,
            self.uid,
            std::process::id(),
        )?;
        unit.verify(deadline).await?;
        unit.verify_fragment(&capsule.executable_path, self.capsule_sha256)?;
        let owner = OrdinaryProcessPin::bind(&capsule, &unit, deadline)?;
        unit.verify(deadline).await?;
        owner.verify_current()?;
        if Instant::now() >= deadline {
            return Err("ordinary_startup_deadline_expired");
        }
        Ok(QualifiedOrdinaryStartup {
            capsule,
            lane,
            unit,
            owner,
        })
    }
}

/// Entry from the deterministic ordinary user unit. Complete all read-only
/// qualification before configuring or serving a fresh runtime namespace.
pub(super) fn run_ordinary_entry(args: &[String]) -> Result<serde_json::Value, String> {
    let uid = unsafe { libc::geteuid() };
    let launch = OrdinaryLaunch::parse(args, uid).map_err(str::to_string)?;
    let deadline = Instant::now() + std::time::Duration::from_secs(15);
    let verifier = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("ordinary_startup_runtime_unavailable: {error}"))?;
    let startup = verifier
        .block_on(launch.qualify_entry(deadline))
        .map_err(str::to_string)?;
    drop(verifier);

    // The sealed lane supplies these values after preflight. Set them before
    // building the multithreaded daemon runtime, as for the legacy launcher.
    std::env::set_var(crate::runtime_host::RUNTIME_HOST_ENV, "1");
    std::env::set_var("AGENT_BROWSER_SOCKET_DIR", &startup.capsule.socket_dir);
    for (name, value) in [
        (
            "AGENT_BROWSER_RUNTIME_PROFILE",
            startup.lane.runtime_profile.as_deref(),
        ),
        (
            "AGENT_BROWSER_CONFIG",
            startup.lane.service_config_path.as_deref(),
        ),
    ] {
        match value {
            Some(value) => std::env::set_var(name, value),
            None => std::env::remove_var(name),
        }
    }
    let runtime = crate::native::daemon::build_runtime(
        std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(1),
    )?;
    runtime.block_on(startup.serve(deadline))
}

/// Pre-start result carrying the same unit and held process to publication.
struct QualifiedOrdinaryStartup {
    capsule: OrdinaryStartupCapsule,
    lane: super::SessionSupervisorManifest,
    unit: OrdinaryUnitPin,
    owner: OrdinaryProcessPin,
}

impl QualifiedOrdinaryStartup {
    async fn serve(self, deadline: Instant) -> Result<serde_json::Value, String> {
        let Self {
            capsule,
            lane,
            unit,
            owner,
        } = self;
        unit.verify(deadline).await.map_err(str::to_string)?;
        owner.verify_current().map_err(str::to_string)?;
        if Instant::now() >= deadline {
            return Err("ordinary_startup_deadline_expired".into());
        }
        let namespace = ordinary_namespace(&unit.name, unit.uid).map_err(str::to_string)?;
        RuntimeHostIngressRepository::new(namespace.join("ingress.json"))
            .ensure_ordinary_slot_absent(
                &owner.boot,
                &capsule.socket_dir,
                &capsule.generation_id,
                &capsule.executable_sha256,
            )?;
        if Instant::now() >= deadline {
            return Err("ordinary_startup_deadline_expired".into());
        }
        crate::native::daemon::run_ordinary_daemon(
            lane,
            capsule.socket_dir,
            capsule.generation_id,
            unit,
            owner,
            deadline,
        )
        .await?;
        Ok(serde_json::json!({"state": "stopped", "unit": capsule.unit}))
    }
}

/// Immutable Source-side input for one owner-selected unit and one lane.
/// Decoding checks the contract shape. Only the startup admission path can
/// qualify the manager, invocation and filesystem inputs as current.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OrdinaryStartupCapsule {
    schema_version: String,
    owner_uid: u32,
    unit: String,
    unit_fragment: PathBuf,
    socket_dir: PathBuf,
    generation_id: String,
    executable_path: PathBuf,
    executable_sha256: String,
    lane_session: String,
    lane_manifest_sha256: String,
    stream_port: u16,
    candidate_manifest_sha256: String,
    executable_closure_sha256: String,
    artifact_seal_sha256: String,
}

impl OrdinaryStartupCapsule {
    fn decode(bytes: &[u8], actual_uid: u32, selected_unit: &str) -> Result<Self, &'static str> {
        let namespace = ordinary_namespace(selected_unit, actual_uid)?;
        let capsule: Self =
            serde_json::from_slice(bytes).map_err(|_| "ordinary_startup_capsule_invalid")?;
        if capsule.schema_version != "agent-browser.ordinary-startup.v1"
            || capsule.owner_uid != actual_uid
            || capsule.unit != selected_unit
            || capsule.socket_dir.as_os_str() != namespace.join("sockets").as_os_str()
            || capsule
                .unit_fragment
                .file_name()
                .and_then(|name| name.to_str())
                != Some(selected_unit)
        {
            return Err("ordinary_startup_capsule_scope_mismatch");
        }
        ordinary_startup_path(&capsule.unit_fragment)?;
        ordinary_startup_path(&capsule.executable_path)?;
        if capsule.stream_port < 1024
            || !crate::validation::is_valid_session_name(&capsule.lane_session)
            || !crate::validation::is_valid_session_name(&capsule.generation_id)
            || ![
                &capsule.executable_sha256,
                &capsule.lane_manifest_sha256,
                &capsule.candidate_manifest_sha256,
                &capsule.executable_closure_sha256,
                &capsule.artifact_seal_sha256,
            ]
            .into_iter()
            .all(|digest| is_sha256(digest))
        {
            return Err("ordinary_startup_capsule_identity_invalid");
        }
        Ok(capsule)
    }

    /// Validate the exact lane document without resolving any legacy manifests.
    fn verify_lane(&self, bytes: &[u8]) -> Result<super::SessionSupervisorManifest, &'static str> {
        use sha2::{Digest, Sha256};

        if format!("{:x}", Sha256::digest(bytes)) != self.lane_manifest_sha256 {
            return Err("ordinary_startup_lane_digest_mismatch");
        }
        let lane: super::SessionSupervisorManifest =
            serde_json::from_slice(bytes).map_err(|_| "ordinary_startup_lane_manifest_invalid")?;
        super::validate_manifest(&lane).map_err(|_| "ordinary_startup_lane_manifest_invalid")?;
        if lane.session != self.lane_session
            || Path::new(&lane.executable_path).as_os_str() != self.executable_path.as_os_str()
            || lane.executable_sha256 != self.executable_sha256
            || lane.stream_port != self.stream_port
        {
            return Err("ordinary_startup_lane_mismatch");
        }
        Ok(lane)
    }

    /// Verify the sealed candidate documents. The process pin separately
    /// verifies the bytes of the held executable against this same digest.
    fn verify_artifact(
        &self,
        manifest: &[u8],
        closure: &[u8],
        seal: &[u8],
    ) -> Result<(), &'static str> {
        use agent_browser_candidate::{
            ArtifactClass, CandidateManifest, ExecutableInputClosure, SealedArtifact,
        };
        use sha2::{Digest, Sha256};

        for (bytes, expected) in [
            (manifest, &self.candidate_manifest_sha256),
            (closure, &self.executable_closure_sha256),
            (seal, &self.artifact_seal_sha256),
        ] {
            if format!("{:x}", Sha256::digest(bytes)) != *expected {
                return Err("ordinary_startup_artifact_document_digest_mismatch");
            }
        }
        let manifest: CandidateManifest = serde_json::from_slice(manifest)
            .map_err(|_| "ordinary_startup_candidate_manifest_invalid")?;
        let closure: ExecutableInputClosure = serde_json::from_slice(closure)
            .map_err(|_| "ordinary_startup_executable_closure_invalid")?;
        let seal: SealedArtifact =
            serde_json::from_slice(seal).map_err(|_| "ordinary_startup_artifact_seal_invalid")?;
        seal.validate_candidate_manifest(&manifest, &closure, &self.candidate_manifest_sha256)
            .map_err(|_| "ordinary_startup_artifact_seal_mismatch")?;
        if manifest.artifact_class != ArtifactClass::ProductionShaped
            || manifest.binary_sha256 != self.executable_sha256
        {
            return Err("ordinary_startup_candidate_executable_mismatch");
        }
        Ok(())
    }
}

/// Read the exact bytes pinned by the unit before decoding a startup capsule.
/// The caller still has to qualify the manager and the selected unit itself.
fn read_pinned_startup_file(
    namespace: &Path,
    filename: &str,
    uid: u32,
    digest: &str,
) -> Result<Vec<u8>, &'static str> {
    use sha2::{Digest, Sha256};
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd};

    let max_bytes = match filename {
        // A production closure includes a digest for each build input.
        "executable-input-closure.json" => 1024 * 1024,
        _ => 64 * 1024,
    };
    if Path::new(filename)
        .file_name()
        .and_then(|name| name.to_str())
        != Some(filename)
        || !is_sha256(digest)
        || !namespace.is_absolute()
        || !namespace
            .canonicalize()
            .is_ok_and(|path| path.as_os_str() == namespace.as_os_str())
    {
        return Err("ordinary_startup_input_invalid");
    }
    let dir = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(namespace)
        .map_err(|_| "ordinary_startup_namespace_unavailable")?;
    let held_dir = dir
        .metadata()
        .map_err(|_| "ordinary_startup_namespace_unavailable")?;
    if held_dir.uid() != uid || held_dir.mode() & 0o7777 != 0o700 {
        return Err("ordinary_startup_namespace_unqualified");
    }
    let leaf = CString::new(filename).map_err(|_| "ordinary_startup_input_invalid")?;
    // Open relative to the held directory and refuse special files before reading.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            leaf.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        return Err("ordinary_startup_file_unavailable");
    }
    // A successful openat returns an owned descriptor.
    let file = unsafe { fs::File::from_raw_fd(fd) };
    let before = file
        .metadata()
        .map_err(|_| "ordinary_startup_file_unavailable")?;
    if !before.is_file()
        || before.uid() != uid
        || before.mode() & 0o7777 != 0o600
        || before.nlink() != 1
        || before.len() == 0
        || before.len() > max_bytes
    {
        return Err("ordinary_startup_file_unqualified");
    }
    let mut bytes = Vec::new();
    (&file)
        .take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "ordinary_startup_file_unavailable")?;
    let same_file = |meta: &fs::Metadata| {
        meta.is_file()
            && meta.nlink() == 1
            && ExecutablePin::from(meta) == ExecutablePin::from(&before)
    };
    if bytes.len() as u64 != before.len()
        || !file.metadata().is_ok_and(|meta| same_file(&meta))
        || !fs::symlink_metadata(namespace.join(filename)).is_ok_and(|meta| same_file(&meta))
        || !fs::symlink_metadata(namespace).is_ok_and(|meta| {
            meta.is_dir()
                && meta.uid() == uid
                && meta.mode() & 0o7777 == 0o700
                && (meta.dev(), meta.ino()) == (held_dir.dev(), held_dir.ino())
        })
    {
        return Err("ordinary_startup_input_changed");
    }
    if format!("{:x}", Sha256::digest(&bytes)) != digest {
        return Err("ordinary_startup_digest_mismatch");
    }
    Ok(bytes)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ControlRefusal {
    success: bool,
    error: String,
}

/// Check the exact owned Unix peer and prove its request loop is serving.
/// The returned readiness is scoped to this listener only. The caller still
/// has to join the unit, process start, executable and loopback stream.
async fn observe_owned_control(
    backend: &RuntimeHostBackend,
    owner_uid: u32,
    deadline: Instant,
) -> Result<bool, &'static str> {
    if Instant::now() >= deadline {
        return Ok(false);
    }
    if backend.topology != RuntimeHostTopology::SingleHost
        || backend.pid == 0
        || !backend.socket_dir.is_absolute()
    {
        return Err("ordinary_control_scope_invalid");
    }

    let namespace = || {
        let directory = fs::symlink_metadata(&backend.socket_dir)?;
        let canonical = backend.socket_dir.canonicalize()?;
        if !directory.is_dir()
            || directory.uid() != owner_uid
            || directory.mode() & 0o7777 != 0o700
            || canonical != backend.socket_dir
        {
            return Err(std::io::Error::from(ErrorKind::PermissionDenied));
        }
        Ok((directory.dev(), directory.ino()))
    };
    let original_namespace = match namespace() {
        Ok(identity) => identity,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err("ordinary_control_namespace_unqualified"),
    };
    let path = backend
        .socket_dir
        .join(format!("{RUNTIME_HOST_ENDPOINT_KEY}.sock"));
    let same_socket = |meta: &fs::Metadata| {
        meta.file_type().is_socket()
            && meta.uid() == owner_uid
            && meta.mode() & 0o7777 == 0o600
            && format!("unix:{}:{}", meta.dev(), meta.ino()) == backend.socket_identity
    };
    match fs::symlink_metadata(&path) {
        Ok(meta) if same_socket(&meta) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        _ => return Err("ordinary_control_socket_unqualified"),
    }

    if Instant::now() >= deadline {
        return Ok(false);
    }
    let mut stream = match timeout_at(deadline, UnixStream::connect(&path)).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(error))
            if matches!(
                error.kind(),
                ErrorKind::NotFound | ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(false)
        }
        Err(_) => return Ok(false),
        Ok(Err(_)) => return Err("ordinary_control_connect_refused"),
    };
    let verify_peer = |stream: &UnixStream| {
        let peer = stream
            .peer_cred()
            .map_err(|_| "ordinary_control_peer_unavailable")?;
        if peer.pid().and_then(|pid| u32::try_from(pid).ok()) != Some(backend.pid)
            || peer.uid() != owner_uid
        {
            return Err("ordinary_control_peer_mismatch");
        }
        Ok(())
    };
    verify_peer(&stream)?;
    if !serving_proof(&mut stream, deadline).await? {
        return Ok(false);
    }
    verify_peer(&stream)?;
    if namespace().ok() != Some(original_namespace)
        || !fs::symlink_metadata(&path).is_ok_and(|metadata| same_socket(&metadata))
    {
        return Err("ordinary_control_socket_changed");
    }
    Ok(Instant::now() < deadline)
}

#[derive(PartialEq, Eq)]
struct ExecutablePin {
    identity: (u64, u64),
    bytes: u64,
    modified: (i64, i64),
    changed: (i64, i64),
    mode: u32,
    uid: u32,
}

impl From<&fs::Metadata> for ExecutablePin {
    fn from(metadata: &fs::Metadata) -> Self {
        Self {
            identity: (metadata.dev(), metadata.ino()),
            bytes: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
            mode: metadata.mode(),
            uid: metadata.uid(),
        }
    }
}

/// Immutable initial process identity supplied by the trusted unit owner.
pub(crate) struct OrdinaryProcessPin {
    pid: u32,
    uid: u32,
    boot: String,
    start_token: String,
    executable_path: PathBuf,
    executable: fs::File,
    executable_pin: ExecutablePin,
    sha256: String,
}

impl OrdinaryProcessPin {
    /// Open and hash the selected executable once, outside the readiness loop.
    fn bind(
        capsule: &OrdinaryStartupCapsule,
        unit: &OrdinaryUnitPin,
        deadline: Instant,
    ) -> Result<Self, &'static str> {
        if Instant::now() >= deadline {
            return Err("ordinary_startup_deadline_expired");
        }
        let pid = unit.pid;
        let uid = unit.uid;
        let executable_path = capsule.executable_path.clone();
        if pid != std::process::id()
            || uid != unsafe { libc::geteuid() }
            || !executable_path
                .canonicalize()
                .is_ok_and(|path| path.as_os_str() == executable_path.as_os_str())
        {
            return Err("ordinary_process_scope_invalid");
        }
        let boot = crate::process_identity::current_boot_epoch()
            .ok_or("ordinary_process_boot_unavailable")?;
        let start_token = current_process_start_token(pid, &boot)?;
        let executable = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&executable_path)
            .map_err(|_| "ordinary_executable_unavailable")?;
        let before = executable
            .metadata()
            .map_err(|_| "ordinary_executable_unavailable")?;
        if !before.is_file()
            || before.mode() & 0o022 != 0
            || before.mode() & 0o111 == 0
            || before.len() == 0
        {
            return Err("ordinary_executable_invalid");
        }
        let executable_pin = ExecutablePin::from(&before);
        let sha256 = super::sha256_reader((&executable).take(before.len().saturating_add(1)))
            .map_err(|_| "ordinary_executable_hash_unavailable")?;
        if sha256 != capsule.executable_sha256 {
            return Err("ordinary_executable_hash_mismatch");
        }
        let pin = Self {
            pid,
            uid,
            boot,
            start_token,
            executable_path,
            executable,
            executable_pin,
            sha256,
        };
        pin.verify_current()?;
        if Instant::now() >= deadline {
            return Err("ordinary_startup_deadline_expired");
        }
        Ok(pin)
    }

    pub(crate) fn identity(&self) -> crate::process_identity::RecordedProcessIdentity {
        crate::process_identity::RecordedProcessIdentity {
            pid: self.pid,
            start_token: self.start_token.clone(),
            executable_path: self.executable_path.to_str().map(str::to_owned),
            browser_family: None,
        }
    }

    pub(crate) fn boot(&self) -> &str {
        &self.boot
    }

    pub(crate) fn executable_sha256(&self) -> &str {
        &self.sha256
    }

    pub(crate) fn verify(&self, backend: &RuntimeHostBackend) -> Result<(), &'static str> {
        if self.pid != backend.pid || self.sha256 != backend.binary_sha256 {
            return Err("ordinary_process_identity_changed");
        }
        self.verify_current()
    }

    fn verify_current(&self) -> Result<(), &'static str> {
        if crate::process_identity::current_boot_epoch().as_deref() != Some(&self.boot) {
            return Err("ordinary_process_identity_changed");
        }
        let process = PathBuf::from(format!("/proc/{}", self.pid));
        let read_start = || match current_process_start_token(self.pid, &self.boot) {
            Ok(token) if token == self.start_token => Ok(()),
            Ok(_) => Err("ordinary_process_identity_changed"),
            Err(error) => Err(error),
        };
        read_start()?;
        let same_executable = |metadata: &fs::Metadata| {
            metadata.is_file() && ExecutablePin::from(metadata) == self.executable_pin
        };
        if !fs::symlink_metadata(&process).is_ok_and(|meta| meta.is_dir() && meta.uid() == self.uid)
            || !self
                .executable
                .metadata()
                .is_ok_and(|metadata| same_executable(&metadata))
            || !fs::symlink_metadata(&self.executable_path)
                .is_ok_and(|metadata| same_executable(&metadata))
            || fs::read_link(process.join("exe")).ok().as_deref() != Some(&self.executable_path)
            || !fs::metadata(process.join("exe")).is_ok_and(|metadata| same_executable(&metadata))
        {
            return Err("ordinary_process_executable_changed");
        }
        read_start()
    }
}

fn current_process_start_token(pid: u32, boot: &str) -> Result<String, &'static str> {
    let stat = fs::File::open(format!("/proc/{pid}/stat"))
        .map_err(|_| "ordinary_process_start_unavailable")?;
    process_start_token(stat, pid, boot)
}

fn process_start_token(stat: impl Read, pid: u32, boot: &str) -> Result<String, &'static str> {
    let mut bytes = String::new();
    stat.take(8193)
        .read_to_string(&mut bytes)
        .map_err(|_| "ordinary_process_start_unavailable")?;
    if bytes.len() > 8192 {
        return Err("ordinary_process_start_invalid");
    }
    let ticks = selected_start_ticks(&bytes, pid).ok_or("ordinary_process_start_invalid")?;
    Ok(format!("{boot}:{ticks}"))
}

fn selected_start_ticks(stat: &str, expected_pid: u32) -> Option<&str> {
    let (pid, remainder) = stat.split_once(" (")?;
    if pid.parse::<u32>().ok()? != expected_pid {
        return None;
    }
    let (_, tail) = remainder.rsplit_once(") ")?;
    let mut fields = tail.split_ascii_whitespace();
    if matches!(fields.next()?, "X" | "x" | "Z") {
        return None;
    }
    fields
        .nth(18)
        .filter(|ticks| ticks.parse::<u64>().is_ok_and(|value| value > 0))
}

/// The exact loaded ordinary unit and its original manager invocation.
pub(crate) struct OrdinaryUnitPin {
    name: String,
    fragment: PathBuf,
    invocation_id: String,
    uid: u32,
    pid: u32,
}

impl OrdinaryUnitPin {
    pub(crate) fn new(
        name: String,
        fragment: PathBuf,
        invocation_id: String,
        uid: u32,
        pid: u32,
    ) -> Result<Self, &'static str> {
        ordinary_unit_stem(&name)?;
        if !fragment.is_absolute()
            || fragment
                .file_name()
                .is_none_or(|file| file != name.as_str())
            || invocation_id.len() != 32
            || !invocation_id.bytes().all(|ch| ch.is_ascii_hexdigit())
            || invocation_id.bytes().all(|ch| ch == b'0')
            || pid == 0
        {
            return Err("ordinary_unit_pin_invalid");
        }
        Ok(Self {
            name,
            fragment,
            invocation_id,
            uid,
            pid,
        })
    }

    fn publication_path(&self, socket_dir: &Path) -> Result<PathBuf, &'static str> {
        let namespace = ordinary_namespace(&self.name, self.uid)?;
        if socket_dir != namespace.join("sockets") {
            return Err("ordinary_publication_namespace_mismatch");
        }
        Ok(namespace.join("ingress.json"))
    }

    /// Compare the named manager fragment to the deterministic selected unit.
    /// Call this between manager observations to detect changed loaded policy.
    fn verify_fragment(&self, executable: &Path, capsule_sha256: &str) -> Result<(), &'static str> {
        let canonical = || {
            self.fragment
                .canonicalize()
                .is_ok_and(|path| path.as_os_str() == self.fragment.as_os_str())
        };
        if !canonical() {
            return Err("ordinary_unit_fragment_unqualified");
        }
        let expected = render_ordinary_unit(executable, &self.name, self.uid, capsule_sha256)?;
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&self.fragment)
            .map_err(|_| "ordinary_unit_fragment_unavailable")?;
        let before = file
            .metadata()
            .map_err(|_| "ordinary_unit_fragment_unavailable")?;
        if !before.is_file()
            || before.uid() != self.uid
            || before.mode() & 0o022 != 0
            || before.nlink() != 1
            || before.len() != expected.len() as u64
        {
            return Err("ordinary_unit_fragment_unqualified");
        }
        let pin = ExecutablePin::from(&before);
        let same_file = |meta: &fs::Metadata| meta.nlink() == 1 && ExecutablePin::from(meta) == pin;
        let mut bytes = Vec::new();
        (&file)
            .take(before.len() + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| "ordinary_unit_fragment_unavailable")?;
        if bytes != expected.as_bytes()
            || !file.metadata().is_ok_and(|meta| same_file(&meta))
            || !fs::symlink_metadata(&self.fragment).is_ok_and(|meta| same_file(&meta))
            || !canonical()
        {
            return Err("ordinary_unit_fragment_changed");
        }
        Ok(())
    }

    fn verify_properties(&self, output: &str) -> Result<(), &'static str> {
        let mut fields = std::collections::BTreeMap::new();
        for line in output.lines() {
            let (key, value) = line
                .split_once('=')
                .ok_or("ordinary_unit_properties_invalid")?;
            if fields.insert(key, value).is_some() {
                return Err("ordinary_unit_properties_invalid");
            }
        }
        if fields.len() != 10
            || fields.get("Id").copied() != Some(self.name.as_str())
            || fields
                .get("FragmentPath")
                .copied()
                .map(std::ffi::OsStr::new)
                != Some(self.fragment.as_os_str())
            || fields.get("InvocationID").copied() != Some(self.invocation_id.as_str())
            || fields
                .get("MainPID")
                .and_then(|value| value.parse::<u32>().ok())
                != Some(self.pid)
            || fields.get("LoadState").copied() != Some("loaded")
            || fields.get("ActiveState").copied() != Some("active")
            || fields.get("SubState").copied() != Some("running")
            || fields.get("Restart").copied() != Some("no")
            || fields.get("NeedDaemonReload").copied() != Some("no")
            || fields.get("DropInPaths").copied() != Some("")
        {
            return Err("ordinary_unit_identity_changed");
        }
        Ok(())
    }

    async fn verify(&self, deadline: Instant) -> Result<(), &'static str> {
        use std::process::Stdio;

        let runtime = PathBuf::from(format!("/run/user/{}", self.uid));
        let bus = runtime.join("bus");
        if unsafe { libc::geteuid() } != self.uid
            || !fs::symlink_metadata(&runtime).is_ok_and(|meta| {
                meta.is_dir() && meta.uid() == self.uid && meta.mode() & 0o7777 == 0o700
            })
            || !fs::symlink_metadata(&bus)
                .is_ok_and(|meta| meta.file_type().is_socket() && meta.uid() == self.uid)
        {
            return Err("ordinary_unit_manager_unqualified");
        }
        if Instant::now() >= deadline {
            return Err("ordinary_unit_observation_timeout");
        }

        let mut child = tokio::process::Command::new("/usr/bin/systemctl")
            .env_clear()
            .env("LC_ALL", "C")
            .env("XDG_RUNTIME_DIR", &runtime)
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path={}", bus.display()),
            )
            .args([
                "--user",
                "--no-pager",
                "show",
                // Require an explicit empty DropInPaths rather than a missing property.
                "--all",
                &self.name,
                "--property=Id",
                "--property=FragmentPath",
                "--property=InvocationID",
                "--property=MainPID",
                "--property=LoadState",
                "--property=ActiveState",
                "--property=SubState",
                "--property=Restart",
                "--property=NeedDaemonReload",
                "--property=DropInPaths",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| "ordinary_unit_observation_unavailable")?;
        let stdout = child
            .stdout
            .take()
            .ok_or("ordinary_unit_observation_unavailable")?;
        let observation = async {
            let mut bytes = Vec::new();
            stdout
                .take(8193)
                .read_to_end(&mut bytes)
                .await
                .map_err(|_| "ordinary_unit_observation_unavailable")?;
            if bytes.len() > 8192 {
                return Err("ordinary_unit_properties_invalid");
            }
            if !child
                .wait()
                .await
                .map_err(|_| "ordinary_unit_observation_unavailable")?
                .success()
            {
                return Err("ordinary_unit_observation_unavailable");
            }
            let properties =
                std::str::from_utf8(&bytes).map_err(|_| "ordinary_unit_properties_invalid")?;
            self.verify_properties(properties)
        };
        timeout_at(deadline, observation)
            .await
            .map_err(|_| "ordinary_unit_observation_timeout")??;
        if Instant::now() >= deadline {
            return Err("ordinary_unit_observation_timeout");
        }
        Ok(())
    }
}

/// Match both owned endpoints, fenced by the exact unit, process and binary.
/// All Source ports for one prequalified ordinary unit. This has no public
/// constructor path from browser commands or the workstation selector.
pub(crate) struct OrdinaryPublication {
    backend: RuntimeHostBackend,
    unit: OrdinaryUnitPin,
    owner: OrdinaryProcessPin,
    stream: Arc<StreamServer>,
    stream_inode: u64,
    ingress: RuntimeHostIngressRepository,
}

impl OrdinaryPublication {
    pub(crate) fn bind(
        backend: RuntimeHostBackend,
        unit: OrdinaryUnitPin,
        owner: OrdinaryProcessPin,
        stream_port: u16,
        stream: Arc<StreamServer>,
    ) -> Result<Self, &'static str> {
        if backend.topology != RuntimeHostTopology::SingleHost
            || unit.pid != backend.pid
            || owner.pid != backend.pid
            || unit.uid != owner.uid
            || owner.sha256 != backend.binary_sha256
            || stream_port < 1024
            || stream.port() != stream_port
        {
            return Err("ordinary_publication_owner_mismatch");
        }
        let ingress =
            RuntimeHostIngressRepository::new(unit.publication_path(&backend.socket_dir)?);
        let stream_inode = stream.ordinary_reservation_inode(owner.uid)?;
        Ok(Self {
            backend,
            unit,
            owner,
            stream,
            stream_inode,
            ingress,
        })
    }

    pub(crate) fn backend(&self) -> &RuntimeHostBackend {
        &self.backend
    }

    pub(crate) fn boot(&self) -> &str {
        &self.owner.boot
    }

    fn verify_reservation(&self) -> Result<(), &'static str> {
        if self.backend.pid != std::process::id()
            || self.stream.ordinary_reservation_inode(self.owner.uid)? != self.stream_inode
        {
            return Err("ordinary_stream_reservation_identity_changed");
        }
        Ok(())
    }

    pub(crate) async fn observe_reservation(&self, deadline: Instant) -> Result<bool, String> {
        self.observe_with(deadline, || {
            self.verify_reservation()?;
            Ok(true)
        })
        .await
        .map_err(str::to_string)
    }

    pub(crate) async fn observe_listener(&self, deadline: Instant) -> Result<bool, String> {
        self.observe_with(deadline, || {
            observe_owned_loopback_stream(
                self.backend.pid,
                self.owner.uid,
                self.stream.port(),
                self.stream_inode,
                deadline,
            )
        })
        .await
        .map_err(str::to_string)
    }

    async fn observe_with(
        &self,
        deadline: Instant,
        stream_ready: impl FnOnce() -> Result<bool, &'static str>,
    ) -> Result<bool, &'static str> {
        if Instant::now() >= deadline {
            return Ok(false);
        }
        self.unit.verify(deadline).await?;
        self.owner.verify(&self.backend)?;
        if !observe_owned_control(&self.backend, self.owner.uid, deadline).await?
            || Instant::now() >= deadline
            || !stream_ready()?
        {
            return Ok(false);
        }
        self.unit.verify(deadline).await?;
        self.owner.verify(&self.backend)?;
        Ok(Instant::now() < deadline)
    }

    pub(crate) fn activate_stream(&self, deadline: Instant) -> Result<(), String> {
        self.verify_reservation()
            .and_then(|_| self.owner.verify(&self.backend))
            .map_err(|_| "ordinary_host_publication_uncertain".to_string())?;
        if Instant::now() >= deadline {
            return Err("ordinary_host_publication_uncertain".into());
        }
        self.stream
            .activate_ordinary()
            .map_err(|_| "ordinary_host_publication_uncertain".to_string())
    }

    pub(crate) async fn publish<CommitGuard>(
        self: Arc<Self>,
        deadline: Instant,
        begin_commit: impl FnOnce() -> Result<CommitGuard, String> + Send + 'static,
    ) -> Result<RuntimeHostIngressRegistry, String> {
        let runtime = tokio::runtime::Handle::current();
        // The deadline bounds the ingress link and the returned guard keeps
        // retirement serialized with the local write and readback.
        tokio::task::spawn_blocking(move || {
            self.ingress.publish_ordinary_first(
                self.backend.clone(),
                &self.owner.boot,
                deadline.into_std(),
                || {
                    if runtime.block_on(self.observe_reservation(deadline))? {
                        Ok(())
                    } else {
                        Err("ordinary_host_no_longer_ready".to_string())
                    }
                },
                || {
                    let guard = begin_commit()?;
                    self.owner.verify(&self.backend).map_err(str::to_string)?;
                    self.verify_reservation().map_err(str::to_string)?;
                    let socket = self
                        .backend
                        .socket_dir
                        .join(format!("{RUNTIME_HOST_ENDPOINT_KEY}.sock"));
                    let matches = fs::symlink_metadata(socket).is_ok_and(|meta| {
                        meta.file_type().is_socket()
                            && meta.uid() == self.owner.uid
                            && meta.mode() & 0o7777 == 0o600
                            && format!("unix:{}:{}", meta.dev(), meta.ino())
                                == self.backend.socket_identity
                    });
                    if !matches {
                        return Err("ordinary_control_socket_changed".into());
                    }
                    Ok(guard)
                },
            )
        })
        .await
        .map_err(|_| "ordinary_host_publication_uncertain".to_string())?
    }
}

fn observe_owned_loopback_stream(
    pid: u32,
    uid: u32,
    port: u16,
    expected_inode: u64,
    deadline: Instant,
) -> Result<bool, &'static str> {
    let process = format!("/proc/{pid}");
    let listener_inode = || {
        let mut bytes = Vec::new();
        fs::File::open(format!("{process}/net/tcp"))
            .and_then(|file| file.take(MAX_TCP_TABLE + 1).read_to_end(&mut bytes))
            .map_err(|_| "ordinary_stream_table_unavailable")?;
        if bytes.len() as u64 > MAX_TCP_TABLE {
            return Err("ordinary_stream_table_too_large");
        }
        let table = std::str::from_utf8(&bytes).map_err(|_| "ordinary_stream_table_invalid")?;
        loopback_listener_inode(table, port, uid)
    };

    let Some(inode) = listener_inode()? else {
        return Ok(false);
    };
    if inode != expected_inode {
        return Err("ordinary_stream_listener_changed");
    }
    // /proc/PID/net/tcp reports the network namespace, not PID ownership.
    // A matching socket must also be held by this exact process.
    let files =
        fs::read_dir(format!("{process}/fd")).map_err(|_| "ordinary_stream_owner_unavailable")?;
    for (index, entry) in files.enumerate() {
        if Instant::now() >= deadline {
            return Ok(false);
        }
        if index >= MAX_OWNER_FDS {
            return Err("ordinary_stream_owner_inventory_too_large");
        }
        let entry = entry.map_err(|_| "ordinary_stream_owner_unavailable")?;
        match fs::read_link(entry.path()) {
            Ok(target) if descriptor_is_listener(&target, inode) => {
                if listener_inode()? != Some(inode)
                    || !fs::read_link(entry.path())
                        .is_ok_and(|target| descriptor_is_listener(&target, inode))
                {
                    return Err("ordinary_stream_listener_changed");
                }
                return Ok(Instant::now() < deadline);
            }
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(_) => return Err("ordinary_stream_owner_unavailable"),
        }
    }
    Err("ordinary_stream_listener_not_owned")
}

fn loopback_listener_inode(table: &str, port: u16, uid: u32) -> Result<Option<u64>, &'static str> {
    let address = u32::from_ne_bytes([127, 0, 0, 1]);
    let exact = format!("{address:08X}:{port:04X}");
    let mut selected = None;
    for row in table.lines().skip(1) {
        let mut fields = row.split_ascii_whitespace();
        if fields.nth(1) != Some(&exact) || fields.nth(1) != Some("0A") {
            continue;
        }
        let observed_uid = fields.nth(3).and_then(|value| value.parse::<u32>().ok());
        let inode = fields
            .nth(1)
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|inode| *inode > 0);
        if observed_uid != Some(uid) || inode.is_none() || selected.is_some() {
            return Err("ordinary_stream_listener_mismatch");
        }
        selected = inode;
    }
    Ok(selected)
}

fn descriptor_is_listener(target: &Path, inode: u64) -> bool {
    target.as_os_str() == format!("socket:[{inode}]").as_str()
}

async fn serving_proof(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    deadline: Instant,
) -> Result<bool, &'static str> {
    if Instant::now() >= deadline {
        return Ok(false);
    }
    let exchange = async {
        // The existing daemon rejects this exact unauthenticated frame before
        // lane selection. No capability, command or caller identity is sent.
        stream
            .write_all(b"{}\n")
            .await
            .map_err(|_| "ordinary_control_write_failed")?;
        let mut input = BufReader::new(stream.take((MAX_CONTROL_REPLY + 1) as u64));
        let mut line = Vec::new();
        input
            .read_until(b'\n', &mut line)
            .await
            .map_err(|_| "ordinary_control_read_failed")?;
        if line.len() > MAX_CONTROL_REPLY || !line.ends_with(b"\n") {
            return Err("ordinary_control_response_invalid");
        }
        let refusal: ControlRefusal =
            serde_json::from_slice(&line).map_err(|_| "ordinary_control_response_mismatch")?;
        if refusal.success || refusal.error != "Unauthorized daemon command" {
            return Err("ordinary_control_response_mismatch");
        }
        Ok(Instant::now() < deadline)
    };
    match timeout_at(deadline, exchange).await {
        Ok(result) => result,
        Err(_) => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn ordinary_startup_refuses_a_different_pinned_lane() {
        use sha2::{Digest, Sha256};

        let mut lane = serde_json::json!({
            "schemaVersion": "agent-browser.session-supervisor.v1",
            "session": "fixture-lane",
            "executablePath": "/fixture/bin/agent-browser",
            "executableSha256": "0".repeat(64),
            "streamPort": 7345,
            "runtimeProfile": "fixture-profile",
            "provenance": {"packageVersion": "0.1.0", "installedAt": "fixture", "installedBy": "fixture"}
        });
        let digest = |bytes: &[u8]| format!("{:x}", Sha256::digest(bytes));
        let mut capsule = serde_json::json!({
            "schemaVersion": "agent-browser.ordinary-startup.v1",
            "ownerUid": 1000,
            "unit": "agent-browser-ordinary-fixture.service",
            "unitFragment": "/fixture/agent-browser-ordinary-fixture.service",
            "socketDir": "/run/user/1000/agent-browser-ordinary-fixture/sockets",
            "generationId": "generation-fixture",
            "executablePath": "/fixture/bin/agent-browser",
            "executableSha256": "0".repeat(64),
            "laneSession": "fixture-lane",
            "laneManifestSha256": "1".repeat(64),
            "streamPort": 7345,
            "candidateManifestSha256": "2".repeat(64),
            "executableClosureSha256": "3".repeat(64),
            "artifactSealSha256": "4".repeat(64),
        });
        let mut verify = |bytes: &[u8], pinned: &str| {
            capsule["laneManifestSha256"] = serde_json::json!(pinned);
            OrdinaryStartupCapsule::decode(
                &serde_json::to_vec(&capsule).unwrap(),
                1000,
                "agent-browser-ordinary-fixture.service",
            )
            .unwrap()
            .verify_lane(bytes)
        };
        let exact = serde_json::to_vec(&lane).unwrap();
        let pinned = digest(&exact);
        assert_eq!(
            verify(&exact, &pinned).unwrap().runtime_profile.as_deref(),
            Some("fixture-profile")
        );
        assert!(verify(&exact, &"f".repeat(64)).is_err());
        for (key, wrong) in [
            ("session", serde_json::json!("other-lane")),
            ("streamPort", serde_json::json!(7346)),
            ("executablePath", serde_json::json!("/other/agent-browser")),
            ("executableSha256", serde_json::json!("e".repeat(64))),
        ] {
            let original = lane[key].clone();
            lane[key] = wrong;
            let altered = serde_json::to_vec(&lane).unwrap();
            assert_eq!(
                verify(&altered, &digest(&altered)).unwrap_err(),
                "ordinary_startup_lane_mismatch"
            );
            lane[key] = original;
        }
    }

    #[test]
    fn ordinary_startup_requires_the_same_sealed_executable() {
        use agent_browser_candidate::{
            ArtifactClass, BuildIdentity, BuildProfileConfiguration, CandidateManifest,
            ExecutableInput, ExecutableInputClosure, ExecutableInputContext, InputCategory,
            SealedArtifact, SourceProvenance, SourceTreeState,
        };
        use sha2::{Digest, Sha256};

        let digest = |bytes: &[u8]| format!("{:x}", Sha256::digest(bytes));
        let closure = ExecutableInputClosure::new(
            ExecutableInputContext {
                target: "x86_64-unknown-linux-gnu".into(),
                toolchain: "rustc 1.90.0".into(),
                cargo_profile: "release".into(),
                resolved_build_profile: BuildProfileConfiguration::production_release(),
                features: vec!["service".into()],
                reviewed_environment_inputs: Default::default(),
            },
            [
                ("cli/src/main.rs", InputCategory::RustSource),
                (
                    "packages/dashboard/out/index.html",
                    InputCategory::EmbeddedDashboard,
                ),
                ("scripts/fixture.sh", InputCategory::EmbeddedAsset),
            ]
            .into_iter()
            .map(|(path, category)| ExecutableInput {
                path: path.into(),
                sha256: "a".repeat(64),
                category,
            })
            .collect(),
        )
        .unwrap();
        let artifact_class = ArtifactClass::ProductionShaped;
        let binary = "b".repeat(64);
        let support = "c".repeat(64);
        let manifest = CandidateManifest::new(
            SourceProvenance {
                commit: "d".repeat(40),
                tree: "e".repeat(64),
                state: SourceTreeState::Clean,
            },
            &closure,
            artifact_class,
            binary.clone(),
            support.clone(),
            "2026-11-30T00:00:00Z".into(),
        )
        .unwrap();
        let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
        let closure_bytes = serde_json::to_vec(&closure).unwrap();
        let seal = SealedArtifact::new(
            "fixture-build",
            BuildIdentity::new(&closure, artifact_class),
            binary.clone(),
            support,
            digest(&manifest_bytes),
        )
        .unwrap();
        let seal_bytes = serde_json::to_vec(&seal).unwrap();
        let mut capsule = OrdinaryStartupCapsule {
            schema_version: "agent-browser.ordinary-startup.v1".into(),
            owner_uid: 1000,
            unit: "agent-browser-ordinary-fixture.service".into(),
            unit_fragment: "/fixture/agent-browser-ordinary-fixture.service".into(),
            socket_dir: "/run/user/1000/agent-browser-ordinary-fixture/sockets".into(),
            generation_id: "generation-fixture".into(),
            executable_path: "/fixture/agent-browser".into(),
            executable_sha256: binary,
            lane_session: "fixture-lane".into(),
            lane_manifest_sha256: "f".repeat(64),
            stream_port: 7345,
            candidate_manifest_sha256: digest(&manifest_bytes),
            executable_closure_sha256: digest(&closure_bytes),
            artifact_seal_sha256: digest(&seal_bytes),
        };
        assert!(capsule
            .verify_artifact(&manifest_bytes, &closure_bytes, &seal_bytes)
            .is_ok());
        let mut other_bytes = closure_bytes.clone();
        other_bytes.push(b' ');
        assert!(capsule
            .verify_artifact(&manifest_bytes, &other_bytes, &seal_bytes)
            .is_err());
        capsule.executable_sha256 = "f".repeat(64);
        assert!(capsule
            .verify_artifact(&manifest_bytes, &closure_bytes, &seal_bytes)
            .is_err());
        capsule.executable_sha256 = "b".repeat(64);
        let mut seal = seal;
        seal.operation_id = "other-build".into();
        let seal_bytes = serde_json::to_vec(&seal).unwrap();
        capsule.artifact_seal_sha256 = digest(&seal_bytes);
        assert!(capsule
            .verify_artifact(&manifest_bytes, &closure_bytes, &seal_bytes)
            .is_err());
    }

    #[test]
    fn ordinary_startup_capsule_binds_the_selected_unit_and_namespace() {
        let unit = "agent-browser-ordinary-fixture.service";
        let namespace = "/run/user/1000/agent-browser-ordinary-fixture";
        let fragment = "/fixture/agent-browser-ordinary-fixture.service";
        let mut body = serde_json::json!({
            "schemaVersion": "agent-browser.ordinary-startup.v1",
            "ownerUid": 1000,
            "unit": unit,
            "unitFragment": fragment,
            "socketDir": format!("{namespace}/sockets"),
            "generationId": "generation-fixture",
            "executablePath": "/fixture/bin/agent-browser",
            "executableSha256": "0".repeat(64),
            "laneSession": "ordinary-fixture",
            "laneManifestSha256": "1".repeat(64),
            "streamPort": 7345,
            "candidateManifestSha256": "2".repeat(64),
            "executableClosureSha256": "3".repeat(64),
            "artifactSealSha256": "4".repeat(64),
        });
        let parse = |value: &serde_json::Value, owner_uid, unit_name| {
            OrdinaryStartupCapsule::decode(
                &serde_json::to_vec(value).unwrap(),
                owner_uid,
                unit_name,
            )
        };
        let capsule = parse(&body, 1000, unit).unwrap();
        assert_eq!(capsule.socket_dir, Path::new(namespace).join("sockets"));
        assert_eq!(capsule.stream_port, 7345);
        assert!(parse(&body, 1001, unit).is_err());
        assert!(parse(&body, 1000, "agent-browser-ordinary-other.service").is_err());
        body["socketDir"] = serde_json::json!("/run/user/1000/agent-browser/sockets");
        assert!(parse(&body, 1000, unit).is_err());
        body["socketDir"] = serde_json::json!(format!("{namespace}/sockets"));
        body["executableClosureSha256"] = serde_json::json!("3".repeat(63));
        assert!(parse(&body, 1000, unit).is_err());
        body["executableClosureSha256"] = serde_json::json!("3".repeat(64));
        body["unreviewedField"] = serde_json::json!(true);
        assert!(parse(&body, 1000, unit).is_err());
    }

    #[test]
    fn ordinary_startup_command_refuses_before_manager_qualification() {
        let malformed = ["session", "supervisor", "run-ordinary-host"].map(str::to_owned);
        assert_eq!(
            super::super::run_session_supervisor_inner(&malformed).unwrap_err(),
            "ordinary_startup_unit_arguments_invalid"
        );
        let uid = unsafe { libc::geteuid() };
        let prefixed = vec![
            "--json".to_string(),
            "session".to_string(),
            "supervisor".to_string(),
            "run-ordinary-host".to_string(),
            "agent-browser-ordinary-fixture.service".to_string(),
            format!("/run/user/{uid}/agent-browser-ordinary-fixture/startup.json"),
            "1".repeat(64),
        ];
        assert_eq!(
            super::super::run_session_supervisor_inner(&prefixed).unwrap_err(),
            "ordinary_startup_unit_arguments_invalid"
        );
    }

    #[test]
    fn ordinary_startup_accepts_only_the_rendered_capsule_arguments() {
        let unit = "agent-browser-ordinary-fixture.service";
        let path = "/run/user/1000/agent-browser-ordinary-fixture/startup.json";
        let digest = "1".repeat(64);
        let mut args = vec![unit.to_string(), path.to_string(), digest.clone()];
        let launch = OrdinaryLaunch::parse(&args, 1000).unwrap();
        assert_eq!(launch.namespace, Path::new(path).parent().unwrap());
        assert_eq!(launch.capsule_sha256, digest);
        assert!(OrdinaryLaunch::parse(&args, 1001).is_err());
        for unselected in [
            "/tmp/startup.json",
            "/run/user/1000/agent-browser-ordinary-fixture/./startup.json",
        ] {
            args[1] = unselected.to_string();
            assert!(OrdinaryLaunch::parse(&args, 1000).is_err());
        }
        args[1] = path.to_string();
        args[2] = "wrong-digest".to_string();
        assert!(OrdinaryLaunch::parse(&args, 1000).is_err());
        args[2] = digest;
        args.push("surplus".to_string());
        assert!(OrdinaryLaunch::parse(&args, 1000).is_err());
    }

    #[test]
    fn ordinary_startup_unit_pins_exact_exec_and_does_not_restart() {
        let unit = "agent-browser-ordinary-fixture.service";
        let executable = Path::new("/fixture/generations/g1/bin/agent-browser");
        let digest = "1".repeat(64);
        let fragment = render_ordinary_unit(executable, unit, 1000, &digest).unwrap();
        let lines = fragment.lines().collect::<Vec<_>>();
        let expected = format!("ExecStart=\"/fixture/generations/g1/bin/agent-browser\" session supervisor run-ordinary-host agent-browser-ordinary-fixture.service \"/run/user/1000/agent-browser-ordinary-fixture/startup.json\" {digest}");
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.starts_with("ExecStart="))
                .copied()
                .collect::<Vec<_>>(),
            [expected.as_str()]
        );
        assert!(lines.contains(&"Restart=no"));
        assert!(lines.contains(&"NoNewPrivileges=true"));
        assert!(!lines.contains(&"[Install]"));
        assert!(render_ordinary_unit(
            executable,
            "agent-browser-runtime-host.service",
            1000,
            &digest
        )
        .is_err());
        assert!(render_ordinary_unit(executable, unit, 1000, "no-pin").is_err());
        assert!(
            render_ordinary_unit(Path::new("/fixture/$UNSELECTED"), unit, 1000, &digest).is_err()
        );
        assert!(
            render_ordinary_unit(Path::new("/fixture/../agent-browser"), unit, 1000, &digest)
                .is_err()
        );
    }

    #[test]
    fn ordinary_startup_reads_only_the_pinned_private_bytes() {
        use sha2::{Digest, Sha256};
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir =
            std::env::temp_dir().join(format!("ab-ordinary-startup-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let dir = dir.canonicalize().unwrap();
        let path = dir.join("startup.json");
        let original = b"{\"fixture\":true}\n";
        fs::write(&path, original).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let digest = format!("{:x}", Sha256::digest(original));
        let uid = unsafe { libc::geteuid() };
        let read = || read_pinned_startup_file(&dir, "startup.json", uid, &digest);

        assert_eq!(read().unwrap(), original);
        fs::write(&path, b"{\"fixture\":false}\n").unwrap();
        assert_eq!(read().unwrap_err(), "ordinary_startup_digest_mismatch");
        let moved = dir.join("prior.json");
        fs::rename(&path, &moved).unwrap();
        fs::write(&moved, original).unwrap();
        symlink(&moved, &path).unwrap();
        assert!(read().is_err());
        fs::remove_file(&path).unwrap();
        fs::hard_link(&moved, &path).unwrap();
        assert!(read().is_err());
        fs::remove_file(&path).unwrap();
        fs::rename(&moved, &path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read().is_err());
        fs::remove_file(&path).unwrap();
        fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn ordinary_publication_uses_only_the_selected_unit_namespace() {
        let unit = OrdinaryUnitPin::new(
            "agent-browser-ordinary-fixture.service".to_string(),
            PathBuf::from("/fixture/agent-browser-ordinary-fixture.service"),
            "0123456789abcdef0123456789abcdef".to_string(),
            1000,
            119,
        )
        .unwrap();
        let namespace = PathBuf::from("/run/user/1000/agent-browser-ordinary-fixture");
        let socket_dir = namespace.join("sockets");
        assert_eq!(
            unit.publication_path(&socket_dir),
            Ok(namespace.join("ingress.json"))
        );
        assert!(unit
            .publication_path(Path::new("/run/user/1000/agent-browser/sockets"))
            .is_err());
        assert!(unit
            .publication_path(Path::new("/run/user/1000/agent-browser-dev/sockets"))
            .is_err());
        assert!(unit
            .publication_path(Path::new(
                "/run/user/1001/agent-browser-ordinary-fixture/sockets"
            ))
            .is_err());
    }

    #[test]
    fn ordinary_startup_refuses_changed_or_aliased_unit_bytes() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = std::env::temp_dir().join(format!("ab-ordinary-unit-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        let name = "agent-browser-ordinary-fixture.service";
        let path = dir.join(name);
        let uid = unsafe { libc::geteuid() };
        let pin =
            OrdinaryUnitPin::new(name.into(), path.clone(), "1".repeat(32), uid, 119).unwrap();
        let digest = "2".repeat(64);
        let executable = Path::new("/fixture/agent-browser");
        let exact = render_ordinary_unit(executable, name, uid, &digest).unwrap();
        fs::write(&path, &exact).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(pin.verify_fragment(executable, &digest).is_ok());
        assert!(pin.verify_fragment(executable, &"3".repeat(64)).is_err());
        fs::write(&path, exact.replace("Restart=no", "Restart=always")).unwrap();
        assert!(pin.verify_fragment(executable, &digest).is_err());
        fs::write(&path, &exact).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o664)).unwrap();
        assert!(pin.verify_fragment(executable, &digest).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let other = dir.join("other.service");
        fs::rename(&path, &other).unwrap();
        symlink(&other, &path).unwrap();
        assert!(pin.verify_fragment(executable, &digest).is_err());
        fs::remove_file(path).unwrap();
        fs::remove_file(other).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn ordinary_unit_requires_exact_invocation_main_pid_and_fragment() {
        let id = "0123456789abcdef0123456789abcdef";
        let unit = OrdinaryUnitPin::new(
            "agent-browser-ordinary-fixture.service".to_string(),
            PathBuf::from("/fixture/agent-browser-ordinary-fixture.service"),
            id.to_string(),
            1000,
            119,
        )
        .unwrap();
        let properties = format!("Id=agent-browser-ordinary-fixture.service\nFragmentPath=/fixture/agent-browser-ordinary-fixture.service\nInvocationID={id}\nMainPID=119\nLoadState=loaded\nActiveState=active\nSubState=running\nRestart=no\nNeedDaemonReload=no\nDropInPaths=\n");
        assert_eq!(unit.verify_properties(&properties), Ok(()));
        for altered in [
            properties.replace("MainPID=119", "MainPID=120"),
            properties.replace(id, "fedcba9876543210fedcba9876543210"),
            properties.replace("/fixture/", "/dev-fixture/"),
            properties.replace("SubState=running", "SubState=exited"),
            properties.replace("Restart=no", "Restart=on-failure"),
            properties.replace("NeedDaemonReload=no", "NeedDaemonReload=yes"),
            properties.replace("DropInPaths=", "DropInPaths=/fixture/override.conf"),
            properties.replace("DropInPaths=\n", ""),
            properties.replace("FragmentPath=/fixture/", "FragmentPath=/fixture/./"),
            format!("{properties}MainPID=119\n"),
        ] {
            assert!(unit.verify_properties(&altered).is_err());
        }
        assert!(OrdinaryUnitPin::new(
            "agent-browser-runtime-host.service".to_string(),
            PathBuf::from("/fixture/agent-browser-runtime-host.service"),
            id.to_string(),
            1000,
            119,
        )
        .is_err());
    }

    #[test]
    fn ordinary_startup_binds_boot_and_bounded_process_start() {
        let tail = (0..18).map(|_| "0").collect::<Vec<_>>().join(" ");
        let sample = format!("119 (owner with ) name) S {tail} 87654 1 2");
        let boot = "linux:fixture-boot";
        assert_eq!(
            process_start_token(sample.as_bytes(), 119, boot).unwrap(),
            "linux:fixture-boot:87654"
        );
        assert!(process_start_token(sample.as_bytes(), 120, boot).is_err());
        let overlong = format!("{sample}{}", " ".repeat(8193));
        assert!(process_start_token(overlong.as_bytes(), 119, boot).is_err());
    }

    #[test]
    fn ordinary_process_start_requires_exact_pid_and_nonterminal_state() {
        let tail = (0..18).map(|_| "0").collect::<Vec<_>>().join(" ");
        let sample = format!("119 (owner) name) S {tail} 87654 1 2");
        assert_eq!(selected_start_ticks(&sample, 119), Some("87654"));
        assert_eq!(selected_start_ticks(&sample, 120), None);
        assert_eq!(
            selected_start_ticks(&sample.replace(") S ", ") Z "), 119),
            None
        );
        assert_eq!(
            selected_start_ticks(&sample.replace("87654", "bad"), 119),
            None
        );
        assert_eq!(selected_start_ticks("119 (truncated) S 0", 119), None);
    }

    #[tokio::test]
    async fn ordinary_socket_readback_joins_reservation_and_listener_inode() {
        let (stream, _) = StreamServer::start_ordinary(0, "fixture".into(), |_| false).unwrap();
        let uid = unsafe { libc::geteuid() };
        let pid = std::process::id();
        let port = stream.port();
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        let inode = stream.ordinary_reservation_inode(uid).unwrap();
        assert_eq!(
            observe_owned_loopback_stream(pid, uid, port, inode, deadline),
            Ok(false)
        );
        stream.activate_ordinary().unwrap();
        assert_eq!(
            observe_owned_loopback_stream(pid, uid, port, inode, deadline),
            Ok(true)
        );
        assert_eq!(
            observe_owned_loopback_stream(pid, uid, port, 0, deadline),
            Err("ordinary_stream_listener_changed")
        );
        assert!(stream.activate_ordinary().is_err());
        stream.shutdown().await;
    }

    #[test]
    fn ordinary_loopback_rows_need_the_selected_process_descriptor() {
        let listener = |host: &str, uid, inode| {
            format!("  0: {host}:9B24 00000000:0000 0A 00000000:00000000 00:00000000 00000000 {uid} 0 {inode} 1")
        };
        let table = |rows: &[String]| {
            format!("sl local_address rem_address st tx_queue tr tm->when retrnsmt uid timeout inode\n{}", rows.join("\n"))
        };
        let loopback = format!("{:08X}", u32::from_ne_bytes([127, 0, 0, 1]));
        let owned = table(&[listener(&loopback, 1000, 812)]);
        assert_eq!(loopback_listener_inode(&owned, 39716, 1000), Ok(Some(812)));
        assert!(!descriptor_is_listener(
            std::path::Path::new("socket:[813]"),
            812
        ));
        assert!(!descriptor_is_listener(
            std::path::Path::new("/tmp/socket:[812]"),
            812
        ));
        assert!(descriptor_is_listener(
            std::path::Path::new("socket:[812]"),
            812
        ));

        let foreign = table(&[listener(&loopback, 1001, 812)]);
        assert_eq!(
            loopback_listener_inode(&foreign, 39716, 1000),
            Err("ordinary_stream_listener_mismatch")
        );
        let collision = table(&[
            listener(&loopback, 1000, 812),
            listener(&loopback, 1000, 813),
        ]);
        assert_eq!(
            loopback_listener_inode(&collision, 39716, 1000),
            Err("ordinary_stream_listener_mismatch")
        );
        assert_eq!(
            loopback_listener_inode(&table(&[listener("00000000", 1000, 812)]), 39716, 1000),
            Ok(None)
        );
    }

    #[tokio::test]
    async fn ordinary_serving_proof_requires_the_bounded_no_dispatch_response() {
        for (response, expected) in [
            (
                &b"{\"success\":false,\"error\":\"Unauthorized daemon command\"}\n"[..],
                Ok(true),
            ),
            (
                &b"{\"success\":true}\n"[..],
                Err("ordinary_control_response_mismatch"),
            ),
            (&[b'x'; 129][..], Err("ordinary_control_response_invalid")),
        ] {
            let (mut observer, mut daemon) = tokio::io::duplex(512);
            let responder = tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut request = [0; 3];
                daemon.read_exact(&mut request).await.unwrap();
                assert_eq!(&request, b"{}\n");
                daemon.write_all(response).await.unwrap();
            });
            assert_eq!(
                serving_proof(&mut observer, Instant::now() + Duration::from_secs(1)).await,
                expected
            );
            responder.await.unwrap();
        }

        let (mut observer, _unserved) = tokio::io::duplex(512);
        assert_eq!(
            serving_proof(&mut observer, Instant::now() + Duration::from_millis(20)).await,
            Ok(false)
        );
    }
}
