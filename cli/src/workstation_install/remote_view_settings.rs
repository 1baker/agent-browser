use super::{workstation_bytes_sha256, Value};
use std::{collections::BTreeMap, env, fs, io, path::Path};

pub(super) const FILE_NAME: &str = "remote-view.env";
pub(super) const MANIFEST_KEY: &str = "remoteViewSettingsSha256";

pub(crate) const ORIGIN: &str = "AGENT_BROWSER_REMOTE_VIEW_ORIGIN";
pub(crate) const PUBLIC_ORIGIN: &str = "AGENT_BROWSER_REMOTE_VIEW_PUBLIC_ORIGIN";
pub(crate) const POOL: &str = "AGENT_BROWSER_REMOTE_VIEW_POOL";
pub(crate) const APPLICATION: &str = "AGENT_BROWSER_REMOTE_VIEW_APPLICATION";
pub(crate) const TOKEN_FILE: &str = "AGENT_BROWSER_REMOTE_VIEW_CONTROL_TOKEN_FILE";
pub(crate) const DESKTOP_COUNT: &str = "AGENT_BROWSER_REMOTE_VIEW_DESKTOP_COUNT";
const CONTROL_KEYS: [&str; 5] = [ORIGIN, POOL, APPLICATION, TOKEN_FILE, DESKTOP_COUNT];

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RemoteViewSettings(BTreeMap<String, String>);

impl RemoteViewSettings {
    pub(super) fn read_input(path: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(path)
            .map_err(|error| format!("remote_view_settings_read_failed:{}", error.kind()))?;
        let settings = Self::parse(&text)?;
        settings.check_ambient()?;
        Ok(settings)
    }

    fn parse(text: &str) -> Result<Self, String> {
        let mut settings = BTreeMap::new();
        for line in text.lines() {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (key, value) = line.split_once('=').ok_or("remote_view_settings_invalid")?;
            // Use the same literal values in Rust and systemd's EnvironmentFile parser.
            if (!CONTROL_KEYS.contains(&key) && key != PUBLIC_ORIGIN)
                || value.is_empty()
                || value.trim() != value
                || value
                    .chars()
                    .any(|ch| ch.is_control() || matches!(ch, '\'' | '"' | '\\'))
                || settings
                    .insert(key.to_string(), value.to_string())
                    .is_some()
            {
                return Err("remote_view_settings_invalid".into());
            }
        }
        let get = |key| settings.get(key).cloned();
        if !settings.contains_key(ORIGIN) || !settings.contains_key(POOL) {
            return Err("remote_view_settings_incomplete".into());
        }
        if get(TOKEN_FILE).is_some_and(|path| !Path::new(&path).is_absolute()) {
            return Err("remote_view_settings_token_file_invalid".into());
        }
        crate::native::browser_session_remote_view::validate_remote_view_runtime_settings(
            get(ORIGIN),
            get(POOL),
            get(APPLICATION),
            get(DESKTOP_COUNT),
        )?;
        if let Some(origin) = settings.get(PUBLIC_ORIGIN) {
            crate::native::browser_session_remote_view::public_origin(origin)?;
        }
        Ok(Self(settings))
    }

    pub(crate) fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }

    pub(super) fn environment(&self) -> impl Iterator<Item = (&String, &String)> {
        // The child resolves the public origin from its generation. Leave an
        // explicit inherited override in place.
        self.0
            .iter()
            .filter(|(key, _)| key.as_str() != PUBLIC_ORIGIN)
    }

    pub(super) fn canonical(&self) -> String {
        self.0
            .iter()
            .map(|(key, value)| format!("{key}={value}\n"))
            .collect()
    }

    pub(super) fn digest(&self) -> String {
        workstation_bytes_sha256(self.canonical().as_bytes())
    }

    fn check_ambient(&self) -> Result<(), String> {
        for key in CONTROL_KEYS {
            if let Some(ambient) = env::var_os(key) {
                if self.get(key).map(std::ffi::OsStr::new) != Some(ambient.as_os_str()) {
                    return Err("remote_view_settings_conflict".into());
                }
            }
        }
        Ok(())
    }
}

/// Read only the settings bound by this support manifest. An unbound file or a
/// missing bound file is an integrity failure, not an instruction to use RDP.
pub(super) fn read_generation(support: &Path) -> Result<Option<RemoteViewSettings>, String> {
    let manifest_path = support.join("manifest.json");
    let file = support.join(FILE_NAME);
    let (declared_digest, manifest_sha) = match fs::read(&manifest_path) {
        Ok(bytes) => {
            let manifest: Value = serde_json::from_slice(&bytes)
                .map_err(|_| "remote_view_settings_manifest_invalid")?;
            let digest = manifest
                .get(MANIFEST_KEY)
                .map(|value| {
                    value
                        .as_str()
                        .map(str::to_owned)
                        .ok_or("remote_view_settings_manifest_invalid")
                })
                .transpose()?;
            (digest, Some(workstation_bytes_sha256(&bytes)))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => (None, None),
        Err(_) => return Err("remote_view_settings_manifest_unreadable".into()),
    };
    let metadata = match fs::symlink_metadata(&file) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound && declared_digest.is_none() => {
            return Ok(None);
        }
        Err(_) => return Err("remote_view_settings_unreadable".into()),
    };
    if !metadata.is_file() {
        return Err("remote_view_settings_not_regular".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o7777 != 0o400 {
            return Err("remote_view_settings_mode_invalid".into());
        }
    }
    let text = fs::read_to_string(&file).map_err(|_| "remote_view_settings_unreadable")?;
    if declared_digest.as_deref() != Some(workstation_bytes_sha256(text.as_bytes()).as_str()) {
        return Err("remote_view_settings_digest_mismatch".into());
    }
    if !fs::symlink_metadata(support).is_ok_and(|entry| entry.is_dir()) {
        return Err("remote_view_settings_generation_invalid".into());
    }
    let generation = support
        .parent()
        .ok_or("remote_view_settings_generation_missing")?;
    let generation_path =
        fs::canonicalize(generation).map_err(|_| "remote_view_settings_generation_missing")?;
    let seal = fs::read(generation.join("generation.json"))
        .map_err(|_| "remote_view_settings_generation_missing")?;
    let seal: Value =
        serde_json::from_slice(&seal).map_err(|_| "remote_view_settings_generation_invalid")?;
    let generation_id = generation_path.file_name().and_then(|name| name.to_str());
    if seal["schemaVersion"] != "agent-browser.runtime-generation.v1"
        || seal["generationId"].as_str() != generation_id
        || seal["supportManifestSha256"].as_str() != manifest_sha.as_deref()
        || generation_id
            .and_then(|id| id.rsplit_once('-'))
            .map(|(_, digest)| digest)
            != manifest_sha.as_ref().map(|digest| &digest[..12])
    {
        return Err("remote_view_settings_generation_mismatch".into());
    }
    let settings = RemoteViewSettings::parse(&text)?;
    if settings.canonical() != text {
        return Err("remote_view_settings_not_canonical".into());
    }
    settings.check_ambient()?;
    Ok(Some(settings))
}
