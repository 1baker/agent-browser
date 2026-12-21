use std::sync::{Mutex, MutexGuard};

/// Global mutex shared across all test modules to prevent parallel tests from
/// interfering with each other when mutating environment variables.
pub static ENV_MUTEX: Mutex<()> = Mutex::new(());

/// RAII guard that locks [`ENV_MUTEX`] and restores environment variables on drop.
pub struct EnvGuard<'a> {
    _lock: MutexGuard<'a, ()>,
    vars: Vec<(String, Option<String>)>,
}

impl<'a> EnvGuard<'a> {
    pub fn new(var_names: &[&str]) -> Self {
        let lock = ENV_MUTEX
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let vars = var_names
            .iter()
            .map(|&name| (name.to_string(), std::env::var(name).ok()))
            .collect();
        Self { _lock: lock, vars }
    }

    pub fn set(&self, name: &str, value: &str) {
        debug_assert!(
            self.vars.iter().any(|(n, _)| n == name),
            "EnvGuard::set called with unregistered var: {name}"
        );
        std::env::set_var(name, value);
    }

    pub fn remove(&self, name: &str) {
        debug_assert!(
            self.vars.iter().any(|(n, _)| n == name),
            "EnvGuard::remove called with unregistered var: {name}"
        );
        std::env::remove_var(name);
    }
}

impl Drop for EnvGuard<'_> {
    fn drop(&mut self) {
        for (name, value) in &self.vars {
            match value {
                Some(v) => std::env::set_var(name, v),
                None => std::env::remove_var(name),
            }
        }
    }
}

/// Remove a test-owned tree, including read-only SQLite migration archives.
pub(crate) fn remove_disposable_tree(path: &std::path::Path) -> std::io::Result<()> {
    #[cfg(unix)]
    fn writable_directories(path: &std::path::Path) -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        if !std::fs::symlink_metadata(path)?.is_dir() {
            return Ok(());
        }
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
        for entry in std::fs::read_dir(path)? {
            writable_directories(&entry?.path())?;
        }
        Ok(())
    }

    #[cfg(unix)]
    writable_directories(path)?;
    std::fs::remove_dir_all(path)
}

/// Run a fixture with its own environment and process-local state. The parent
/// reports the child result and returns; the child runs the original assertions.
pub(crate) fn run_in_isolated_process(
    module: &str,
    name: &str,
    environment: &[(&str, &str)],
) -> bool {
    const CHILD: &str = "AGENT_BROWSER_ISOLATED_TEST";
    let (_, module) = module.split_once("::").expect("test module path");
    let test = format!("{module}::{name}");
    if std::env::var(CHILD).as_deref() == Ok(test.as_str()) {
        return false;
    }

    let home = std::env::temp_dir().join(format!("ab-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&home).expect("create isolated test home");
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &test, "--nocapture"])
        .env_clear()
        .envs(environment.iter().copied())
        .env(CHILD, &test)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("XDG_RUNTIME_DIR", home.join("run"))
        .env("RUST_MIN_STACK", "16777216")
        .output();
    let cleanup = remove_disposable_tree(&home);
    let output = output.expect("run isolated fixture");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("running 1 test"),
        "isolated fixture {test} failed: {stdout}{stderr}"
    );
    cleanup.expect("remove isolated test home");
    print!("{stdout}");
    true
}

pub(crate) struct CommandGate {
    pub entered: tokio::sync::oneshot::Sender<()>,
    pub release: tokio::sync::oneshot::Receiver<()>,
}

thread_local! {
    pub(crate) static COMMAND_GATE: std::cell::RefCell<Option<CommandGate>> =
        const { std::cell::RefCell::new(None) };
}
