//! Exact selected-profile proof. Process arguments and FD targets remain local
//! to the observer; only a request-bound closed result crosses the helper pipe.
use super::{ObservedProcessIdentity, ProcessObservation};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Failure {
    PermissionDenied,
    ProcessUnavailable,
    ProcessChanged,
    ForeignUid,
    ProfileUnavailable,
    RootAnchorUnavailable,
    ProfileChanged,
    ProfileAmbiguous,
    FdUnavailable,
    FdPartial,
    FdLimit,
    RequestInvalid,
    TransportUnavailable,
    ResponseInvalid,
    ExecutableUnavailable,
    ExecutableMismatch,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    nonce: String,
    pid: u32,
    start_token: String,
    executable_path: String,
    browser_family: String,
    profile: PathBuf,
    root: Root,
    uid: u32,
    observer_image: Image,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expected_executable_sha256: Option<String>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Image {
    device: u64,
    inode: u64,
    length: u64,
    modified: i64,
    modified_ns: i64,
}

impl Image {
    fn current() -> Result<Self, Failure> {
        // Pin the running image, not a caller-selected executable. The child
        // checks this same identity before it can return any profile proof.
        let metadata =
            std::fs::metadata("/proc/self/exe").map_err(|_| Failure::TransportUnavailable)?;
        Ok(Self::from_metadata(&metadata))
    }

    fn from_metadata(metadata: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            length: metadata.len(),
            modified: metadata.mtime(),
            modified_ns: metadata.mtime_nsec(),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Response {
    request_sha256: String,
    outcome: Result<bool, Failure>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Root {
    path: PathBuf,
    device: u64,
    inode: u64,
}

// This is an internal fixed observation interface, never a caller-supplied
// callback or serialized implementation. Fixtures cannot enable real transport.
trait Probe {
    fn identity(&self, pid: u32) -> ProcessObservation;
    fn uid(&self, pid: u32) -> Result<u32, Failure>;
    fn root(&self, path: &Path) -> Result<Root, Failure>;
    fn files(&self, pid: u32) -> Result<Vec<PathBuf>, Failure>;
    fn executable_matches(&self, pid: u32, expected: &str) -> Result<bool, Failure>;
}

struct Local;

fn io_failure(error: std::io::Error, other: Failure) -> Failure {
    if error.kind() == std::io::ErrorKind::PermissionDenied {
        Failure::PermissionDenied
    } else {
        other
    }
}

impl Probe for Local {
    fn identity(&self, pid: u32) -> ProcessObservation {
        super::linux_process_identity(pid, false)
    }

    fn uid(&self, pid: u32) -> Result<u32, Failure> {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(format!("/proc/{pid}"))
            .map(|value| value.uid())
            .map_err(|error| io_failure(error, Failure::ProcessUnavailable))
    }

    fn root(&self, path: &Path) -> Result<Root, Failure> {
        use std::os::unix::fs::MetadataExt;
        let path = path
            .canonicalize()
            .map_err(|error| io_failure(error, Failure::ProfileUnavailable))?;
        let metadata = std::fs::metadata(&path)
            .map_err(|error| io_failure(error, Failure::ProfileUnavailable))?;
        if !metadata.is_dir() {
            return Err(Failure::ProfileUnavailable);
        }
        Ok(Root {
            path,
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }

    fn executable_matches(&self, pid: u32, expected: &str) -> Result<bool, Failure> {
        let path = format!("/proc/{pid}/exe");
        let mut file = std::fs::File::open(&path)
            .map_err(|error| io_failure(error, Failure::ExecutableUnavailable))?;
        let before = Image::from_metadata(
            &file
                .metadata()
                .map_err(|error| io_failure(error, Failure::ExecutableUnavailable))?,
        );
        let matched = executable_matches(&mut file, expected)?;
        let after = Image::from_metadata(
            &std::fs::metadata(&path)
                .map_err(|error| io_failure(error, Failure::ExecutableUnavailable))?,
        );
        if before != after {
            return Err(Failure::ProcessChanged);
        }
        Ok(matched)
    }

    fn files(&self, pid: u32) -> Result<Vec<PathBuf>, Failure> {
        let entries = std::fs::read_dir(format!("/proc/{pid}/fd"))
            .map_err(|error| io_failure(error, Failure::FdUnavailable))?;
        let mut files = Vec::new();
        for entry in entries.take(4097) {
            if files.len() == 4096 {
                return Err(Failure::FdLimit);
            }
            let entry = entry.map_err(|error| io_failure(error, Failure::FdPartial))?;
            files.push(
                std::fs::read_link(entry.path())
                    .map_err(|error| io_failure(error, Failure::FdPartial))?,
            );
        }
        if files.is_empty() {
            return Err(Failure::FdUnavailable);
        }
        Ok(files)
    }
}

/// Hash only the selected kernel image, with a 640 MiB limit and 64 KiB buffer.
/// The digest remains inside this context; the request supplies a comparison
/// target, not proof. Transport deadlines remain independent and unchanged.
fn executable_matches(reader: &mut impl std::io::Read, expected: &str) -> Result<bool, Failure> {
    const MAX_IMAGE_BYTES: u64 = 640 * 1024 * 1024;
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 65536];
    let mut total = 0_u64;
    loop {
        let count = reader
            .read(&mut buffer)
            .map_err(|error| io_failure(error, Failure::ExecutableUnavailable))?;
        if count == 0 {
            break;
        }
        total += count as u64;
        if total > MAX_IMAGE_BYTES {
            return Err(Failure::ExecutableUnavailable);
        }
        digest.update(&buffer[..count]);
    }
    Ok(hex::encode(digest.finalize()) == expected.to_ascii_lowercase())
}

impl Request {
    fn new(identity: &ObservedProcessIdentity, profile: &Path) -> Result<Self, Failure> {
        Self::bound(
            identity,
            profile,
            Local
                .root(profile)
                .map_err(|_| Failure::RootAnchorUnavailable)?,
        )
    }

    fn bound(
        identity: &ObservedProcessIdentity,
        profile: &Path,
        root: Root,
    ) -> Result<Self, Failure> {
        Ok(Self {
            nonce: uuid::Uuid::new_v4().to_string(),
            pid: identity.pid,
            start_token: identity
                .start_token
                .clone()
                .ok_or(Failure::RequestInvalid)?,
            executable_path: identity
                .executable_path
                .clone()
                .ok_or(Failure::RequestInvalid)?,
            browser_family: identity
                .browser_family
                .clone()
                .ok_or(Failure::RequestInvalid)?,
            profile: profile.to_owned(),
            root,
            uid: unsafe { libc::geteuid() },
            observer_image: Image::current()?,
            expected_executable_sha256: None,
        })
    }

    fn valid(&self) -> bool {
        self.pid > 0
            && self.profile.is_absolute()
            && self.root.path.is_absolute()
            && Path::new(&self.executable_path).is_absolute()
            && !self.start_token.is_empty()
            && !self.browser_family.is_empty()
            && uuid::Uuid::parse_str(&self.nonce).is_ok()
            && self.uid == unsafe { libc::geteuid() }
            && Image::current().as_ref() == Ok(&self.observer_image)
            && self
                .expected_executable_sha256
                .as_ref()
                .is_none_or(|digest| {
                    digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
    }

    fn matches(&self, value: &ObservedProcessIdentity) -> bool {
        value.pid == self.pid
            && value.start_token.as_deref() == Some(&self.start_token)
            && value.executable_path.as_deref() == Some(&self.executable_path)
            && value.browser_family.as_deref() == Some(&self.browser_family)
    }

    fn digest(&self) -> Result<String, Failure> {
        serde_json::to_vec(self)
            .map(|bytes| hex::encode(Sha256::digest(bytes)))
            .map_err(|_| Failure::RequestInvalid)
    }
}

fn exact_identity(
    probe: &impl Probe,
    request: &Request,
) -> Result<ObservedProcessIdentity, Failure> {
    if probe.uid(request.pid)? != request.uid {
        return Err(Failure::ForeignUid);
    }
    match probe.identity(request.pid) {
        ProcessObservation::Observed(value) if request.matches(&value) => Ok(value),
        ProcessObservation::Observed(_) => Err(Failure::ProcessChanged),
        ProcessObservation::Failed { reason } if reason == "linux_proc_exe_permission_denied" => {
            Err(Failure::PermissionDenied)
        }
        _ => Err(Failure::ProcessUnavailable),
    }
}

fn prove(probe: &impl Probe, request: &Request) -> Result<bool, Failure> {
    if !request.valid() {
        return Err(Failure::RequestInvalid);
    }
    let before = exact_identity(probe, request)?;
    let root = probe.root(&request.profile)?;
    if root != request.root {
        return Err(Failure::ProfileChanged);
    }
    let files = probe.files(request.pid)?;
    let image_matches = match &request.expected_executable_sha256 {
        Some(expected) => probe.executable_matches(request.pid, expected)?,
        None => true,
    };
    let after = exact_identity(probe, request)?;
    if before != after {
        return Err(Failure::ProcessChanged);
    }
    if root != probe.root(&request.profile)? {
        return Err(Failure::ProfileChanged);
    }
    if before.command_line.as_ref().is_some_and(|arguments| {
        arguments
            .iter()
            .filter(|argument| {
                argument.as_str() == "--user-data-dir" || argument.starts_with("--user-data-dir=")
            })
            .count()
            > 1
    }) {
        return Err(Failure::ProfileAmbiguous);
    }
    if let Some(actual) = before
        .command_line
        .as_ref()
        .and_then(|arguments| super::command_line_option_value(arguments, "--user-data-dir"))
    {
        if probe.root(Path::new(actual))? != root {
            return Ok(false);
        }
    }
    if !image_matches {
        return Err(Failure::ExecutableMismatch);
    }
    Ok(files.iter().any(|file| {
        [
            "Default/History",
            "Default/Web Data",
            "Default/Network/Cookies",
        ]
        .iter()
        .any(|relative| file == &root.path.join(relative))
    }))
}

fn observe_with(
    local: &impl Probe,
    request: &Request,
    transport: impl FnOnce(&Request) -> Result<Response, Failure>,
    current: impl FnOnce(u32) -> ProcessObservation,
) -> Result<bool, Failure> {
    match prove(local, request) {
        Err(Failure::PermissionDenied) => {
            // Only a classified permission obstruction may change observation
            // context. Wrong profile, partial evidence and unknown errors stop.
            let response = transport(request)?;
            if response.request_sha256 != request.digest()? {
                return Err(Failure::ResponseInvalid);
            }
            if local.uid(request.pid)? != request.uid
                || !matches!(current(request.pid), ProcessObservation::Observed(ref value)
                    if request.matches(value))
            {
                return Err(Failure::ProcessChanged);
            }
            if local.root(&request.profile)? != request.root {
                return Err(Failure::ProfileChanged);
            }
            response.outcome
        }
        result => result,
    }
}

pub(crate) fn observe(identity: &ObservedProcessIdentity, profile: &Path) -> Result<bool, Failure> {
    observe_request(&Request::new(identity, profile)?)
}

/// Admission always supplies its required image hash. General profile reuse
/// does not require a caller image digest and retains the profile-only path.
pub(crate) fn verify_executable(
    identity: &ObservedProcessIdentity,
    profile: &Path,
    expected: &str,
) -> Result<(), String> {
    verify_executable_with(
        identity,
        profile,
        expected,
        Local.root(profile),
        observe_request,
    )
}

fn verify_executable_with(
    identity: &ObservedProcessIdentity,
    profile: &Path,
    expected: &str,
    root: Result<Root, Failure>,
    observer: impl FnOnce(&Request) -> Result<bool, Failure>,
) -> Result<(), String> {
    let result = root
        .and_then(|root| Request::bound(identity, profile, root))
        .and_then(|mut request| {
            request.expected_executable_sha256 = Some(expected.to_owned());
            observer(&request)
        });
    admission_result(result)
}

fn admission_result(result: Result<bool, Failure>) -> Result<(), String> {
    match result {
        Ok(true) => Ok(()),
        Ok(false) => Err("retained_admission_physical_owner_changed".into()),
        Err(failure) => {
            eprintln!("retained_admission_image_observation_detail: {failure:?}");
            Err(match failure {
                Failure::PermissionDenied
                | Failure::ExecutableUnavailable
                | Failure::TransportUnavailable => "retained_admission_executable_unavailable",
                Failure::ProcessUnavailable => "retained_admission_process_missing",
                _ => "retained_admission_physical_owner_changed",
            }
            .into())
        }
    }
}

fn observe_request(request: &Request) -> Result<bool, Failure> {
    observe_with(
        &Local,
        request,
        |request| {
            let bytes = serde_json::to_vec(request).map_err(|_| Failure::RequestInvalid)?;
            let response = super::namespace_observer::observe_profile(&bytes)
                .map_err(|_| Failure::TransportUnavailable)?;
            serde_json::from_slice(&response).map_err(|_| Failure::ResponseInvalid)
        },
        super::observe_process,
    )
}

/// Called only by the fixed internal helper entry, never by supplied code.
pub(super) fn answer(bytes: &[u8]) -> Result<Vec<u8>, String> {
    if bytes.len() >= 8192 {
        return Err("profile_observer_request_invalid".into());
    }
    let request: Request =
        serde_json::from_slice(bytes).map_err(|_| "profile_observer_request_invalid")?;
    if !request.valid() {
        return Err("profile_observer_request_invalid".into());
    }
    let response = Response {
        request_sha256: request
            .digest()
            .map_err(|_| "profile_observer_request_invalid")?,
        outcome: prove(&Local, &request),
    };
    serde_json::to_vec(&response).map_err(|_| "profile_observer_response_invalid".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    struct Fixture {
        identity: ObservedProcessIdentity,
        denied: bool,
        fd_error: Option<Failure>,
        files: Vec<PathBuf>,
        uid: u32,
        changed: Cell<bool>,
        swap_root: bool,
        image_denied: bool,
        hash_reads: Cell<usize>,
        image_partial: bool,
        image_changed: bool,
        image_length: Option<u64>,
    }

    impl Fixture {
        fn new() -> Self {
            Self {
                identity: ObservedProcessIdentity {
                    pid: 42,
                    start_token: Some("linux:boot:123".into()),
                    executable_path: Some("/synthetic/chrome".into()),
                    browser_family: Some("chrome".into()),
                    command_line: None,
                },
                denied: false,
                fd_error: None,
                files: vec![PathBuf::from("/synthetic/profile/Default/History")],
                uid: unsafe { libc::geteuid() },
                changed: Cell::new(false),
                swap_root: false,
                image_denied: false,
                hash_reads: Cell::new(0),
                image_partial: false,
                image_changed: false,
                image_length: None,
            }
        }
    }

    impl Probe for Fixture {
        fn identity(&self, _: u32) -> ProcessObservation {
            if self.denied {
                ProcessObservation::Failed {
                    reason: "linux_proc_exe_permission_denied".into(),
                }
            } else {
                ProcessObservation::Observed(self.identity.clone())
            }
        }
        fn uid(&self, _: u32) -> Result<u32, Failure> {
            Ok(self.uid)
        }
        fn root(&self, path: &Path) -> Result<Root, Failure> {
            Ok(Root {
                path: path.into(),
                device: 1,
                inode: if self.changed.get() { 2 } else { 1 },
            })
        }
        fn executable_matches(&self, _: u32, expected: &str) -> Result<bool, Failure> {
            if self.image_denied {
                return Err(Failure::PermissionDenied);
            }
            self.hash_reads.set(self.hash_reads.get() + 1);
            if self.image_partial {
                struct Partial(bool);
                impl std::io::Read for Partial {
                    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                        if self.0 {
                            return Err(std::io::ErrorKind::UnexpectedEof.into());
                        }
                        self.0 = true;
                        buffer[..3].copy_from_slice(b"abc");
                        Ok(3)
                    }
                }
                return executable_matches(&mut Partial(false), expected);
            }
            if self.image_changed {
                return executable_matches(&mut std::io::Cursor::new(b"changed-image"), expected);
            }
            if let Some(length) = self.image_length {
                return executable_matches(
                    &mut std::io::Read::take(std::io::repeat(0), length),
                    expected,
                );
            }
            executable_matches(&mut std::io::Cursor::new(b"abc"), expected)
        }
        fn files(&self, _: u32) -> Result<Vec<PathBuf>, Failure> {
            if self.swap_root {
                self.changed.set(true);
            }
            self.fd_error.map_or_else(|| Ok(self.files.clone()), Err)
        }
    }

    #[test]
    fn profile_observer_cross_context_uses_same_exact_proof_without_exporting_paths() {
        let host = Fixture::new();
        let mut isolated = Fixture::new();
        isolated.fd_error = Some(Failure::PermissionDenied);
        let request = request(&host);
        let transports = Cell::new(0);
        let result = observe_with(
            &isolated,
            &request,
            |request| {
                transports.set(transports.get() + 1);
                let response = Response {
                    request_sha256: request.digest()?,
                    outcome: prove(&host, request),
                };
                let bytes = serde_json::to_vec(&response).unwrap();
                let text = String::from_utf8(bytes.clone()).unwrap();
                assert!(!text.contains("synthetic"));
                assert!(!text.contains("History"));
                Ok(serde_json::from_slice(&bytes).unwrap())
            },
            |_| ProcessObservation::Observed(host.identity.clone()),
        );
        assert_eq!(result, Ok(true));
        assert_eq!(transports.get(), 1);
    }
    fn request(fixture: &Fixture) -> Request {
        Request::bound(
            &fixture.identity,
            Path::new("/synthetic/profile"),
            fixture.root(Path::new("/synthetic/profile")).unwrap(),
        )
        .unwrap()
    }

    fn remote(fixture: &Fixture, request: &Request) -> Result<Response, Failure> {
        Ok(Response {
            request_sha256: request.digest()?,
            outcome: prove(fixture, request),
        })
    }

    #[test]
    fn profile_observer_local_exact_match_never_delegates_and_wrong_profile_refuses() {
        let mut local = Fixture::new();
        let request = request(&local);
        assert_eq!(
            observe_with(
                &local,
                &request,
                |_| panic!("local match must not delegate"),
                |_| panic!("local match needs no remote readback")
            ),
            Ok(true)
        );
        for file in [
            "/synthetic/profile-other/Default/History",
            "/synthetic/profile/Default/History/upload",
            "/synthetic/other/Default/History",
        ] {
            local.files = vec![file.into()];
            assert_eq!(
                observe_with(
                    &local,
                    &request,
                    |_| panic!("mismatch must not delegate"),
                    |_| panic!("mismatch must not delegate")
                ),
                Ok(false)
            );
        }
    }

    #[test]
    fn profile_observer_unknown_partial_and_foreign_observations_never_delegate() {
        let mut local = Fixture::new();
        let request = request(&local);
        for failure in [Failure::FdPartial, Failure::FdUnavailable, Failure::FdLimit] {
            local.fd_error = Some(failure);
            assert_eq!(
                observe_with(
                    &local,
                    &request,
                    |_| panic!("unknown must not delegate"),
                    |_| panic!("unknown must not delegate")
                ),
                Err(failure)
            );
        }
        local.fd_error = None;
        local.uid += 1;
        assert_eq!(
            observe_with(
                &local,
                &request,
                |_| panic!("foreign UID must not delegate"),
                |_| panic!("foreign UID must not delegate")
            ),
            Err(Failure::ForeignUid)
        );
    }

    #[test]
    fn profile_observer_helper_refuses_changed_process_and_profile_bindings() {
        let host = Fixture::new();
        let original = request(&host);
        for field in [
            "pid", "boot", "start", "exe", "family", "root", "inode", "uid", "image",
        ] {
            let mut request = original.clone();
            match field {
                "pid" => request.pid += 1,
                "boot" => request.start_token = "linux:other:123".into(),
                "start" => request.start_token = "linux:boot:124".into(),
                "exe" => request.executable_path = "/synthetic/other-chrome".into(),
                "family" => request.browser_family = "other".into(),
                "root" => request.root.path = "/synthetic/other".into(),
                "inode" => request.root.inode += 1,
                "uid" => request.uid += 1,
                "image" => request.observer_image.inode += 1,
                _ => unreachable!(),
            }
            assert!(prove(&host, &request).is_err(), "{field}");
        }
    }

    #[test]
    fn profile_observer_rejects_stale_swapped_and_changed_after_transport() {
        let host = Fixture::new();
        let request = request(&host);
        let mut local = Fixture::new();
        local.denied = true;
        let mut stale = request.clone();
        stale.nonce = uuid::Uuid::new_v4().to_string();
        assert_eq!(
            observe_with(
                &local,
                &request,
                |_| remote(&host, &stale),
                |_| ProcessObservation::Observed(host.identity.clone())
            ),
            Err(Failure::ResponseInvalid)
        );
        let mut changed = host.identity.clone();
        changed.start_token = Some("linux:boot:124".into());
        assert_eq!(
            observe_with(
                &local,
                &request,
                |r| remote(&host, r),
                |_| ProcessObservation::Observed(changed)
            ),
            Err(Failure::ProcessChanged)
        );
        assert_eq!(
            observe_with(
                &local,
                &request,
                |_| Err(Failure::TransportUnavailable),
                |_| panic!("failed transport has no proof")
            ),
            Err(Failure::TransportUnavailable)
        );
        assert_eq!(
            observe_with(
                &local,
                &request,
                |r| Ok(Response {
                    request_sha256: r.digest()?,
                    outcome: Err(Failure::FdPartial)
                }),
                |_| ProcessObservation::Observed(host.identity.clone())
            ),
            Err(Failure::FdPartial)
        );
    }

    #[test]
    fn profile_observer_root_change_and_conflicting_arguments_refuse() {
        let mut local = Fixture::new();
        let request = request(&local);
        local.swap_root = true;
        assert_eq!(prove(&local, &request), Err(Failure::ProfileChanged));
        local.swap_root = false;
        local.changed.set(false);
        local.identity.command_line = Some(vec![
            "chrome".into(),
            "--user-data-dir=/synthetic/other".into(),
        ]);
        assert_eq!(prove(&local, &request), Ok(false));
        local.identity.command_line = Some(vec![
            "chrome".into(),
            "--user-data-dir=/synthetic/profile".into(),
            "--user-data-dir=/synthetic/other".into(),
        ]);
        assert_eq!(prove(&local, &request), Err(Failure::ProfileAmbiguous));
    }

    #[test]
    fn profile_observer_caller_root_swap_during_transport_refuses() {
        let host = Fixture::new();
        let request = request(&host);
        let mut local = Fixture::new();
        local.denied = true;
        assert_eq!(
            observe_with(
                &local,
                &request,
                |r| {
                    local.changed.set(true);
                    remote(&host, r)
                },
                |_| ProcessObservation::Observed(host.identity.clone())
            ),
            Err(Failure::ProfileChanged)
        );
        assert!(matches!(
            Request::new(
                &host.identity,
                Path::new("/nonexistent-synthetic-profile-168")
            ),
            Err(Failure::RootAnchorUnavailable)
        ));
    }

    #[test]
    fn profile_observer_real_transport_stays_disabled_and_wire_schema_is_closed() {
        assert_eq!(
            super::super::namespace_observer::observe_profile(b"{}"),
            Err("profile_observer_transport_disabled_in_unit_tests".into())
        );
        let fixture = Fixture::new();
        let request = request(&fixture);
        let mut value = serde_json::to_value(&request).unwrap();
        value["callback"] = serde_json::json!("untrusted-code");
        assert!(answer(&serde_json::to_vec(&value).unwrap()).is_err());
        let value =
            serde_json::json!({"request_sha256": "x", "outcome": {"Ok": true}, "path": "/private"});
        assert!(serde_json::from_value::<Response>(value).is_err());
        assert!(serde_json::from_slice::<Response>(b"not-json").is_err());
    }
    const ABC_SHA256: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    fn admission_fixture() -> Fixture {
        let mut fixture = Fixture::new();
        fixture.identity.pid = 4242;
        fixture.identity.start_token = Some("synthetic-start".into());
        fixture
    }

    // Exercise the production receiving composition and the real proof/hash
    // implementation. Only kernel reads and helper transport are synthetic.
    fn receive(
        local: &Fixture,
        host: &Fixture,
        change: impl FnOnce(&mut crate::native::retained_owner_admission::Request),
    ) -> Result<(), String> {
        use crate::native::retained_owner_admission as admission;
        let (mut requested, state, catalog) = admission::tests::fixture();
        let selected = admission::select(&state, &catalog, &requested).unwrap();
        requested.expected_executable_sha256 = ABC_SHA256.into();
        change(&mut requested);
        admission::observe_with(
            &selected,
            &requested,
            |path| {
                let proof =
                    Request::bound(&local.identity, path, local.root(path).unwrap()).unwrap();
                observe_with(
                    local,
                    &proof,
                    |r| remote(host, r),
                    |_| ProcessObservation::Observed(host.identity.clone()),
                )
                .map(|matched| matched.then_some(local.identity.clone()))
                .map_err(|_| "browser_session_profile_process_identity_unavailable".into())
            },
            |identity, path, expected| {
                verify_executable_with(identity, path, expected, local.root(path), |proof| {
                    observe_with(
                        local,
                        proof,
                        |r| remote(host, r),
                        |_| ProcessObservation::Observed(host.identity.clone()),
                    )
                })
            },
        )
    }

    #[test]
    fn profile_observer_receiving_admission_hashes_in_the_qualified_context() {
        for mode in ["local", "exe_and_fd_denied", "image_open_denied"] {
            let mut local = admission_fixture();
            let host = admission_fixture();
            if mode == "exe_and_fd_denied" {
                local.denied = true;
                local.fd_error = Some(Failure::PermissionDenied);
                local.image_denied = true;
            } else if mode == "image_open_denied" {
                local.image_denied = true;
            }
            assert_eq!(receive(&local, &host, |_| ()), Ok(()), "{mode}");
            assert_eq!(local.hash_reads.get(), usize::from(mode == "local"));
            assert_eq!(host.hash_reads.get(), usize::from(mode != "local"));
        }
    }

    #[test]
    fn profile_observer_receiving_admission_streams_supported_renderer_image() {
        let mut local = admission_fixture();
        local.image_denied = true;
        let mut host = admission_fixture();
        // Public synthetic zero stream with the selected renderer's byte size.
        // Its literal oracle was computed independently with Python hashlib.
        host.image_length = Some(541_222_336);
        assert_eq!(
            receive(&local, &host, |request| {
                request.expected_executable_sha256 =
                    "400f82530f61a0aa1c29ec52cec6c7a8ba4e4b8bf6f27de9e502fb32ce6608ad".into();
            }),
            Ok(())
        );
        assert_eq!(host.hash_reads.get(), 1);
    }

    #[test]
    fn profile_observer_image_stream_accepts_exact_bound_and_refuses_next_byte() {
        let bound = 640 * 1024 * 1024;
        let expected = "152c359a60cc8f22238a15018e40fef383829dac2472e80da6d35cbd5ff6c4e7";
        assert_eq!(
            executable_matches(
                &mut std::io::Read::take(std::io::repeat(0), bound),
                expected
            ),
            Ok(true)
        );
        assert_eq!(
            executable_matches(
                &mut std::io::Read::take(std::io::repeat(0), bound + 1),
                expected
            ),
            Err(Failure::ExecutableUnavailable)
        );
    }

    #[test]
    fn profile_observer_receiving_admission_requires_actual_expected_sha_and_identity() {
        for mode in ["local", "delegated"] {
            for fault in [
                "sha",
                "pid",
                "start",
                "boot",
                "root",
                "image_partial",
                "profile_partial",
                "image",
                "uid",
            ] {
                let mut local = admission_fixture();
                let mut host = admission_fixture();
                if mode == "delegated" {
                    local.denied = true;
                    local.image_denied = true;
                }
                let observer = if mode == "local" {
                    &mut local
                } else {
                    &mut host
                };
                match fault {
                    "boot" => observer.identity.start_token = Some("linux:other-boot:123".into()),
                    "root" => observer.swap_root = true,
                    "image_partial" => observer.image_partial = true,
                    "profile_partial" => observer.fd_error = Some(Failure::FdPartial),
                    "image" => observer.image_changed = true,
                    "uid" => observer.uid += 1,
                    _ => (),
                }
                let result = receive(&local, &host, |request| match fault {
                    "sha" => request.expected_executable_sha256 = "0".repeat(64),
                    "pid" => request.expected_pid += 1,
                    "start" => request.expected_start_token = "changed-start".into(),
                    _ => (),
                });
                assert!(result.is_err(), "{mode}/{fault}");
                if fault == "sha" {
                    assert_eq!(
                        result,
                        Err("retained_admission_physical_owner_changed".into())
                    );
                }
                if fault == "image_partial" {
                    assert_eq!(
                        result,
                        Err("retained_admission_executable_unavailable".into())
                    );
                }
            }
        }
    }

    #[test]
    fn profile_observer_image_outcome_exports_no_executable_digest_or_bytes() {
        let host = Fixture::new();
        let mut proof = request(&host);
        proof.expected_executable_sha256 = Some(ABC_SHA256.into());
        let response = remote(&host, &proof).unwrap();
        assert_eq!(response.outcome, Ok(true));
        let encoded = serde_json::to_string(&response).unwrap();
        assert!(!encoded.contains(ABC_SHA256));
        assert!(!encoded.contains("synthetic"));
        proof.expected_executable_sha256 = Some("invalid".into());
        assert_eq!(prove(&host, &proof), Err(Failure::RequestInvalid));
    }
}
