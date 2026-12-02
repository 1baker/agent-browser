//! Linux relay admission for a Native producer's private Unix endpoint.

use crate::process_identity::{
    current_boot_epoch, observe_process, ProcessObservation, RecordedProcessIdentity,
    VerifiedProcessTermination,
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::{AsFd, AsRawFd, OwnedFd},
        unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};
use tokio::net::{UnixListener, UnixStream};

const REFUSED: &str = "stream_producer_binding_unqualified";
const MAX_RECORD: u64 = 4096;

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Publication {
    schema: u8,
    boot: String,
    pid: u32,
    start: String,
    generation: String,
    profile: String,
    journal_namespace: (u64, u64),
    socket_inode: u64,
}

fn token(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

struct Registry {
    path: PathBuf,
    directory: File,
    uid: u32,
    port: u16,
}

impl Registry {
    fn entry(&self, name: &str) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", self.directory.as_raw_fd())).join(name)
    }

    fn current(&self) -> Result<(), &'static str> {
        let pinned = self.directory.metadata().map_err(|_| REFUSED)?;
        let observed = fs::symlink_metadata(&self.path).map_err(|_| REFUSED)?;
        if observed.is_dir()
            && observed.uid() == self.uid
            && observed.mode() & 0o7777 == 0o700
            && (observed.dev(), observed.ino()) == (pinned.dev(), pinned.ino())
        {
            Ok(())
        } else {
            Err(REFUSED)
        }
    }

    fn metadata(&self, suffix: &str) -> Result<Option<File>, &'static str> {
        let path = self.entry(&format!("{}.{suffix}", self.port));
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(REFUSED),
        };
        let info = file.metadata().map_err(|_| REFUSED)?;
        if !info.is_file()
            || info.uid() != self.uid
            || info.mode() & 0o7777 != 0o600
            || info.nlink() != 1
        {
            return Err(REFUSED);
        }
        Ok(Some(file))
    }

    fn lock(&self) -> Result<Option<File>, &'static str> {
        self.current()?;
        let Some(file) = self.metadata("lock")? else {
            return if self.metadata("json")?.is_none() {
                Ok(None)
            } else {
                Err(REFUSED)
            };
        };
        // The producer must use the same file's exclusive lock for publication
        // and retirement. Never wait behind a writer while forwarding frames.
        let locked = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) };
        if locked != 0 {
            return Err(REFUSED);
        }
        let actual = file.metadata().map_err(|_| REFUSED)?;
        let current = self
            .metadata("lock")?
            .ok_or(REFUSED)?
            .metadata()
            .map_err(|_| REFUSED)?;
        if (actual.dev(), actual.ino()) != (current.dev(), current.ino()) {
            return Err(REFUSED);
        }
        Ok(Some(file))
    }

    fn writer_lock(&self) -> Result<File, &'static str> {
        self.try_writer_lock()?.ok_or(REFUSED)
    }

    fn try_writer_lock(&self) -> Result<Option<File>, &'static str> {
        self.current()?;
        let path = self.entry(&format!("{}.lock", self.port));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
        {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err(REFUSED),
        }
        let file = self.metadata("lock")?.ok_or(REFUSED)?;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return if io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock {
                Ok(None)
            } else {
                Err(REFUSED)
            };
        }
        let info = file.metadata().map_err(|_| REFUSED)?;
        let current = self
            .metadata("lock")?
            .ok_or(REFUSED)?
            .metadata()
            .map_err(|_| REFUSED)?;
        if (info.dev(), info.ino()) != (current.dev(), current.ino()) {
            return Err(REFUSED);
        }
        Ok(Some(file))
    }

    fn read(&self) -> Result<Option<Publication>, &'static str> {
        let Some(file) = self.metadata("json")? else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        file.take(MAX_RECORD + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| REFUSED)?;
        if bytes.len() as u64 > MAX_RECORD {
            return Err(REFUSED);
        }
        let record: Publication = serde_json::from_slice(&bytes).map_err(|_| REFUSED)?;
        if record.schema != 2
            || record.pid == 0
            || record.start.is_empty()
            || !token(&record.generation, 32)
            || !token(&record.profile, 64)
            || record.journal_namespace.1 == 0
            || record.socket_inode == 0
        {
            return Err(REFUSED);
        }
        Ok(Some(record))
    }
}

pub(super) struct Binding {
    registry: Registry,
    publication: Publication,
    process: VerifiedProcessTermination,
    socket: OwnedFd,
    lock_identity: (u64, u64),
}

impl Binding {
    pub(super) fn projection(&self) -> Result<Box<dyn Send>, String> {
        let lock = self.registry.lock()?.ok_or(REFUSED)?;
        let info = lock.metadata().map_err(|_| REFUSED)?;
        if (info.dev(), info.ino()) != self.lock_identity
            || self.registry.read()?.as_ref() != Some(&self.publication)
            || !self.process.is_running().map_err(|_| REFUSED)?
        {
            return Err(REFUSED.into());
        }
        let mut descriptor = libc::pollfd {
            fd: self.socket.as_raw_fd(),
            events: libc::POLLRDHUP,
            revents: 0,
        };
        // A closed peer can leave buffered bytes readable. Refuse before
        // writing any such bytes to the viewer.
        if unsafe { libc::poll(&mut descriptor, 1, 0) } != 0 {
            return Err(REFUSED.into());
        }
        let journal = crate::native::guarded_broker::private_receiver::relay_profile_projection(
            &self.publication.profile,
            self.publication.journal_namespace,
        )?;
        Ok(Box::new((lock, journal)))
    }
}

pub(super) struct PublishedEndpoint {
    registry: Registry,
    record: Publication,
}

impl PublishedEndpoint {
    pub(super) fn bind(
        socket_dir: &Path,
        port: u16,
        profile: String,
        journal_namespace: (u64, u64),
    ) -> Result<(UnixListener, Self), &'static str> {
        if !token(&profile, 64) || journal_namespace.1 == 0 {
            return Err(REFUSED);
        }
        let path = socket_dir.join("stream-producers");
        match fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err(REFUSED),
        }
        let registry = open_registry(path, port)?.ok_or(REFUSED)?;
        let lock = registry.writer_lock()?;
        let boot = current_boot_epoch().ok_or(REFUSED)?;
        if let Some(previous) = registry.read()? {
            let socket = registry.entry(&format!("{}.sock", previous.generation));
            let still_published = match socket.symlink_metadata() {
                Ok(_) => true,
                Err(error) if error.kind() == io::ErrorKind::NotFound => false,
                Err(_) => return Err(REFUSED),
            };
            if previous.boot == boot && still_published {
                match observe_process(previous.pid) {
                    ProcessObservation::Missing => {}
                    ProcessObservation::Observed(process)
                        if process
                            .start_token
                            .as_ref()
                            .is_some_and(|s| s != &previous.start) => {}
                    _ => return Err(REFUSED),
                }
            }
        }

        let pid = std::process::id();
        let ProcessObservation::Observed(process) = observe_process(pid) else {
            return Err(REFUSED);
        };
        let start = process.start_token.ok_or(REFUSED)?;
        let generation = uuid::Uuid::new_v4().simple().to_string();
        let socket = registry.entry(&format!("{generation}.sock"));
        let listener = UnixListener::bind(&socket).map_err(|_| REFUSED)?;
        let info = fs::symlink_metadata(&socket).map_err(|_| REFUSED)?;
        let endpoint = Self {
            registry,
            record: Publication {
                schema: 2,
                boot,
                pid,
                start,
                generation,
                profile,
                journal_namespace,
                socket_inode: info.ino(),
            },
        };
        let publish = (|| {
            fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).map_err(|_| REFUSED)?;
            let temp = endpoint
                .registry
                .entry(&format!("{}.tmp", endpoint.record.generation));
            let current = endpoint.registry.entry(&format!("{port}.json"));
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temp)
                .map_err(|_| REFUSED)?;
            let result: Result<(), &'static str> = (|| {
                let bytes = serde_json::to_vec(&endpoint.record).map_err(|_| REFUSED)?;
                file.write_all(&bytes).map_err(|_| REFUSED)?;
                file.sync_all().map_err(|_| REFUSED)?;
                endpoint.registry.current()?;
                fs::rename(&temp, current).map_err(|_| REFUSED)?;
                Ok(())
            })();
            if result.is_err() {
                let _ = fs::remove_file(temp);
            }
            result
        })();
        if publish.is_err() {
            let _ = endpoint.retire_locked(&lock);
        }
        drop(lock);
        publish?;
        Ok((listener, endpoint))
    }

    pub(super) async fn retire(&self) -> Result<(), &'static str> {
        tokio::time::timeout(super::PROJECTION_WRITE_TIMEOUT, async {
            loop {
                match self.registry.try_writer_lock() {
                    Ok(Some(lock)) => return self.retire_locked(&lock),
                    Err(error) => return Err(error),
                    Ok(None) => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
                }
            }
        })
        .await
        .map_err(|_| REFUSED)?
    }

    fn retire_locked(&self, _lock: &File) -> Result<(), &'static str> {
        if self.registry.read()?.as_ref() == Some(&self.record) {
            fs::remove_file(self.registry.entry(&format!("{}.json", self.registry.port)))
                .map_err(|_| REFUSED)?;
        }
        let socket = self
            .registry
            .entry(&format!("{}.sock", self.record.generation));
        if socket.symlink_metadata().is_ok_and(|m| {
            m.file_type().is_socket()
                && m.uid() == self.registry.uid
                && m.ino() == self.record.socket_inode
        }) {
            fs::remove_file(socket).map_err(|_| REFUSED)?;
        }
        Ok(())
    }
}

impl Drop for PublishedEndpoint {
    fn drop(&mut self) {
        if let Ok(Some(lock)) = self.registry.try_writer_lock() {
            let _ = self.retire_locked(&lock);
        }
    }
}

fn open_registry(path: PathBuf, port: u16) -> Result<Option<Registry>, &'static str> {
    let directory = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)
    {
        Ok(directory) => directory,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(REFUSED),
    };
    let uid = unsafe { libc::geteuid() };
    let registry = Registry {
        path,
        directory,
        uid,
        port,
    };
    registry.current()?;
    Ok(Some(registry))
}

pub(super) async fn connect(
    socket_dir: &Path,
    port: u16,
) -> Result<Option<(UnixStream, Binding)>, &'static str> {
    let Some(registry) = open_registry(socket_dir.join("stream-producers"), port)? else {
        return Ok(None);
    };
    let uid = registry.uid;
    let Some(lock) = registry.lock()? else {
        return Ok(None);
    };
    let Some(publication) = registry.read()? else {
        return Ok(None);
    };
    if current_boot_epoch().as_deref() != Some(publication.boot.as_str()) {
        return Err(REFUSED);
    }

    let socket_path = registry.entry(&format!("{}.sock", publication.generation));
    let verify_socket = || -> Result<(), &'static str> {
        let info = fs::symlink_metadata(&socket_path).map_err(|_| REFUSED)?;
        if !info.file_type().is_socket()
            || info.uid() != uid
            || info.ino() != publication.socket_inode
            || info.nlink() != 1
            || info.mode() & 0o7777 != 0o600
        {
            return Err(REFUSED);
        }
        Ok(())
    };
    verify_socket()?;
    let socket = tokio::time::timeout(
        super::PROJECTION_WRITE_TIMEOUT,
        UnixStream::connect(&socket_path),
    )
    .await
    .map_err(|_| REFUSED)?
    .map_err(|_| REFUSED)?;
    verify_socket()?;
    let credentials = socket.peer_cred().map_err(|_| REFUSED)?;
    if credentials.uid() != uid
        || credentials.pid().and_then(|pid| u32::try_from(pid).ok()) != Some(publication.pid)
    {
        return Err(REFUSED);
    }
    let process = VerifiedProcessTermination::open(&RecordedProcessIdentity {
        pid: publication.pid,
        start_token: publication.start.clone(),
        executable_path: Some(
            std::env::current_exe()
                .map_err(|_| REFUSED)?
                .into_os_string()
                .into_string()
                .map_err(|_| REFUSED)?,
        ),
        browser_family: None,
    })
    .map_err(|_| REFUSED)?
    .ok_or(REFUSED)?;
    let caller = fs::metadata("/proc/self/exe").map_err(|_| REFUSED)?;
    let peer = fs::metadata(format!("/proc/{}/exe", publication.pid)).map_err(|_| REFUSED)?;
    if (caller.dev(), caller.ino()) != (peer.dev(), peer.ino())
        || !process.is_running().map_err(|_| REFUSED)?
    {
        return Err(REFUSED);
    }
    registry.current()?;
    let lock_metadata = lock.metadata().map_err(|_| REFUSED)?;
    let retained = socket.as_fd().try_clone_to_owned().map_err(|_| REFUSED)?;
    Ok(Some((
        socket,
        Binding {
            registry,
            publication,
            process,
            socket: retained,
            lock_identity: (lock_metadata.dev(), lock_metadata.ino()),
        },
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process_identity::{observe_process, ProcessObservation};
    use serde_json::json;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    use tokio::net::UnixListener;

    struct Fixture(PathBuf);

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn private_file(path: &Path) -> File {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .unwrap()
    }

    #[tokio::test]
    async fn publisher_process_fixture() {
        let Some(root) = std::env::var_os("AB_UNIX_PRODUCER_FIXTURE_ROOT") else {
            return;
        };
        let root = PathBuf::from(root);
        let requested: u16 = std::env::var("AB_UNIX_PRODUCER_FIXTURE_PORT")
            .unwrap()
            .parse()
            .unwrap();
        let tcp = tokio::net::TcpListener::bind(("127.0.0.1", requested))
            .await
            .unwrap();
        let port = tcp.local_addr().unwrap().port();
        let (_listener, _endpoint) =
            PublishedEndpoint::bind(&root, port, "a".repeat(64), (1, 1)).unwrap();
        let ready = root.join("ready");
        fs::write(root.join("ready.tmp"), port.to_string()).unwrap();
        fs::rename(root.join("ready.tmp"), ready).unwrap();
        std::future::pending::<()>().await;
    }

    #[tokio::test]
    async fn producer_process_restart_rotates_binding_on_the_same_port() {
        use std::{process::Stdio, time::Duration};

        let root = std::env::temp_dir().join(format!("relay-process-{}", uuid::Uuid::new_v4()));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let fixture = Fixture(root);
        let marker = fixture.0.join("ready");
        let start = |port: u16| {
            tokio::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "native::stream::unix_producer::tests::publisher_process_fixture",
                ])
                .env("AB_UNIX_PRODUCER_FIXTURE_ROOT", &fixture.0)
                .env("AB_UNIX_PRODUCER_FIXTURE_PORT", port.to_string())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .unwrap()
        };
        let ready = || async {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    match fs::read_to_string(&marker) {
                        Ok(port) => return port.parse::<u16>().unwrap(),
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(error) => panic!("fixture marker: {error}"),
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("publisher fixture did not become ready")
        };

        let mut first = start(0);
        let port = ready().await;
        let (_socket, old) = connect(&fixture.0, port).await.unwrap().unwrap();
        assert_eq!(old.publication.pid, first.id().unwrap());
        first.kill().await.unwrap();
        assert!(old.projection().is_err());
        fs::remove_file(&marker).unwrap();

        let mut second = start(port);
        assert_eq!(ready().await, port);
        let (_socket, current) = connect(&fixture.0, port).await.unwrap().unwrap();
        assert_eq!(current.publication.pid, second.id().unwrap());
        assert_ne!(old.publication.generation, current.publication.generation);
        assert!(old.projection().is_err());
        second.kill().await.unwrap();
    }

    #[tokio::test]
    async fn retirement_keeps_the_publication_and_socket_together_under_contention() {
        let path = std::env::temp_dir().join(format!("rp-{}", uuid::Uuid::new_v4().simple()));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        let fixture = Fixture(path);
        let port = 4271;
        let (_listener, endpoint) =
            PublishedEndpoint::bind(&fixture.0, port, "a".repeat(64), (1, 1)).unwrap();
        let lock = endpoint.registry.lock().unwrap().unwrap();
        let directory = fixture.0.join("stream-producers");
        let socket = directory.join(format!("{}.sock", endpoint.record.generation));
        let record = directory.join(format!("{port}.json"));

        let retire = endpoint.retire();
        tokio::pin!(retire);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(30), &mut retire)
                .await
                .is_err()
        );
        assert!(socket.exists() && record.exists());

        drop(lock);
        retire.await.unwrap();
        assert!(!socket.exists() && !record.exists());

        let (_listener, endpoint) =
            PublishedEndpoint::bind(&fixture.0, port, "a".repeat(64), (1, 1)).unwrap();
        let lock = endpoint.registry.lock().unwrap().unwrap();
        let socket = directory.join(format!("{}.sock", endpoint.record.generation));
        drop(endpoint);
        assert!(socket.exists() && record.exists());
        drop(lock);
    }

    #[tokio::test]
    #[allow(
        clippy::await_holding_lock,
        reason = "serialize fixture environment changes"
    )]
    async fn connected_peer_and_generation_are_required_for_projection() {
        let path = std::env::temp_dir().join(format!("rp-{}", uuid::Uuid::new_v4().simple()));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        let fixture = Fixture(path);
        let env = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_TASK_AUTHORITY_DIR"]);
        env.set(
            "AGENT_BROWSER_TASK_AUTHORITY_DIR",
            fixture.0.to_str().unwrap(),
        );

        let port = 4271;
        assert!(connect(&fixture.0, port).await.unwrap().is_none());
        let directory = fixture.0.join("stream-producers");
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .unwrap();

        let generation = "a".repeat(32);
        let socket = directory.join(format!("{generation}.sock"));
        let directory_fd = File::open(&directory).unwrap();
        let short_path = format!(
            "/proc/self/fd/{}/{generation}.sock",
            directory_fd.as_raw_fd()
        );
        let listener = UnixListener::bind(short_path).unwrap();
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
        let lock = private_file(&directory.join(format!("{port}.lock")));
        let record_path = directory.join(format!("{port}.json"));
        drop(private_file(&record_path));

        let pid = std::process::id();
        let ProcessObservation::Observed(observed) = observe_process(pid) else {
            panic!("fixture process identity unavailable");
        };
        let profile_directory = fixture.0.join("profile");
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&profile_directory)
            .unwrap();
        let fence = crate::native::guarded_broker::private_receiver::fence_for_profile(Some(
            &profile_directory,
        ))
        .unwrap();
        let (profile, namespace) = fence.relay_scope().unwrap();
        let original = json!({
            "schema": 2,
            "boot": current_boot_epoch().unwrap(),
            "pid": pid,
            "start": observed.start_token.unwrap(),
            "generation": generation,
            "profile": profile,
            "journalNamespace": namespace,
            "socketInode": fs::symlink_metadata(&socket).unwrap().ino(),
        });
        let publish = |record: &serde_json::Value| {
            // SAFETY: the fixture owns this live lock descriptor.
            assert_eq!(
                unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
                0
            );
            fs::write(&record_path, serde_json::to_vec(record).unwrap()).unwrap();
            assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_UN) }, 0);
        };

        let mut wrong = original.clone();
        wrong["pid"] = json!(if pid == 1 { 2 } else { 1 });
        publish(&wrong);
        assert!(connect(&fixture.0, port).await.is_err());
        let _ = listener.accept().await.unwrap();

        let mut wrong = original.clone();
        wrong["start"] = json!("wrong-start");
        publish(&wrong);
        assert!(connect(&fixture.0, port).await.is_err());
        let _ = listener.accept().await.unwrap();

        publish(&original);
        let (_stream, binding) = connect(&fixture.0, port).await.unwrap().unwrap();
        let (producer, _) = listener.accept().await.unwrap();
        assert!(binding.projection().is_ok());

        let alternate = fixture.0.join("other-authority");
        env.set(
            "AGENT_BROWSER_TASK_AUTHORITY_DIR",
            alternate.to_str().unwrap(),
        );
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(alternate.join("private-epochs"))
            .unwrap();
        assert!(
            binding.projection().is_err(),
            "relay accepted another journal"
        );
        env.set(
            "AGENT_BROWSER_TASK_AUTHORITY_DIR",
            fixture.0.to_str().unwrap(),
        );
        assert!(binding.projection().is_ok());

        let root = fixture.0.join("private-epochs");
        let original_root = fixture.0.join("original-epochs");
        fs::rename(&root, &original_root).unwrap();
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        assert!(
            binding.projection().is_err(),
            "relay accepted a replaced journal"
        );
        assert!(
            fence.projection().is_err(),
            "producer accepted a replaced journal"
        );
        assert!(
            fence.command().is_err(),
            "producer command accepted a replaced journal"
        );
        fs::remove_dir(&root).unwrap();
        fs::rename(&original_root, &root).unwrap();
        assert!(binding.projection().is_ok());
        assert!(fence.projection().is_ok());

        let mut changed = original.clone();
        changed["generation"] = json!("c".repeat(32));
        publish(&changed);
        assert!(binding.projection().is_err());

        publish(&original);
        drop(producer);
        assert!(binding.projection().is_err());
    }
}
