//! Executable settings are capabilities, never part of deserialized config.
//! The ordinary layer merge can withhold a binding but cannot create one.
use std::collections::BTreeMap;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::effective_config::{CampaignOverlay, CampaignSources, cached_remote_campaigns};
use crate::{
    ConfigLayers, USER_CONFIG_FILENAME, apply_version_overrides_with_registered,
    expand_env_vars_in_toml,
};

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[derive(Clone)]
struct Generation {
    home: PathBuf,
    digest: blake3::Hash,
    id: u64,
}

// Keep the same generation across reads of unchanged settings. A failed read
// or a removal revokes every outstanding handle, even if the file is restored.
static CURRENT: Mutex<Option<Arc<Generation>>> = Mutex::new(None);

impl Generation {
    fn is_current(&self) -> bool {
        CURRENT
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|current| current.id == self.id)
            && xai_dirs::resolve_grok_home().as_deref() == Some(&self.home)
    }
}

#[derive(Clone)]
pub struct VerifiedModelCommand {
    generation: Arc<Generation>,
    name: String,
    model_key: String,
    model: String,
    base_url: String,
    api_base_url: Option<String>,
    definition: toml::Value,
}

impl VerifiedModelCommand {
    pub fn definition(&self) -> &toml::Value {
        &self.definition
    }
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn model_key(&self) -> &str {
        &self.model_key
    }
    pub fn home(&self) -> &Path {
        &self.generation.home
    }
    pub fn generation(&self) -> u64 {
        self.generation.id
    }
    pub fn is_current(&self) -> bool {
        self.generation.is_current()
    }

    pub fn permits(&self, model: &str, url: &str) -> bool {
        self.model == model && self.base_url == url && self.is_current()
    }

    pub fn matches_route(&self, model: &str, base_url: &str, api_base_url: Option<&str>) -> bool {
        self.api_base_url.as_deref() == api_base_url && self.permits(model, base_url)
    }
}

#[derive(Clone)]
pub struct VerifiedLoginCommand {
    generation: Arc<Generation>,
    command: String,
    models_base_url: Option<String>,
    models_list_url: Option<String>,
    scope: String,
}

impl VerifiedLoginCommand {
    pub fn command(&self) -> &str {
        &self.command
    }
    pub fn home(&self) -> &Path {
        &self.generation.home
    }
    pub fn scope(&self) -> &str {
        &self.scope
    }
    pub fn is_current(&self) -> bool {
        self.generation.is_current()
    }
    pub fn permits_models(&self, base: Option<&str>, list: Option<&str>) -> bool {
        self.models_base_url.as_deref() == base
            && self.models_list_url.as_deref() == list
            && self.is_current()
    }
}

impl std::fmt::Debug for VerifiedModelCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VerifiedModelCommand")
            .field("model_key", &self.model_key)
            .finish_non_exhaustive()
    }
}

/// A merged document and the commands authorized by the same read of the user file.
pub struct LoadedConfig {
    effective: toml::Value,
    models: BTreeMap<String, VerifiedModelCommand>,
    login: Option<VerifiedLoginCommand>,
}

impl std::ops::Deref for LoadedConfig {
    type Target = toml::Value;
    fn deref(&self) -> &Self::Target {
        &self.effective
    }
}

impl LoadedConfig {
    pub fn load() -> io::Result<Self> {
        Self::load_with(Self::merge_effective, None)
    }

    /// The watcher also diffs the global layer, before campaigns or managed
    /// settings. Both snapshots must refer to the same file read.
    pub fn load_with_global() -> io::Result<(Self, toml::Value)> {
        let mut global = toml::Value::Table(Default::default());
        let loaded = Self::load_with(Self::merge_effective, Some(&mut global))?;
        Ok((loaded, global))
    }

    fn merge_effective(layers: &ConfigLayers) -> toml::Value {
        CampaignOverlay::new(
            layers,
            &CampaignSources::from_process(cached_remote_campaigns()),
        )
        .effective
    }

    pub fn load_disk_only() -> io::Result<Self> {
        Self::load_with(ConfigLayers::effective_config_disk_only, None)
    }

    pub fn model_commands(&self) -> &BTreeMap<String, VerifiedModelCommand> {
        &self.models
    }
    pub fn login_command(&self) -> Option<&VerifiedLoginCommand> {
        self.login.as_ref()
    }

    pub fn revoke(&self) {
        let generation = self
            .login
            .as_ref()
            .map(|c| &c.generation)
            .or_else(|| self.models.values().next().map(|c| &c.generation));
        let mut current = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
        if let (Some(old), Some(active)) = (generation, current.as_ref())
            && Arc::ptr_eq(old, active)
        {
            *current = None;
        }
    }

    fn load_with(
        merge: impl FnOnce(&ConfigLayers) -> toml::Value,
        global: Option<&mut toml::Value>,
    ) -> io::Result<Self> {
        use std::sync::atomic::{AtomicU64, Ordering};

        static NEXT: AtomicU64 = AtomicU64::new(1);
        let mut current = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
        let previous = current.take();
        let (mut user, trusted_home) = read_user()?;
        let declarations = trusted_home.map(|home| (home, user.clone()));
        expand_env_vars_in_toml(&mut user);
        apply_version_overrides_with_registered(&mut user)?;
        if let Some(global) = global {
            global.clone_from(&user);
        }
        let effective = merge(&ConfigLayers::load_with_user(user)?);
        let mut loaded = Self {
            effective,
            models: BTreeMap::new(),
            login: None,
        };
        if let Some((home, raw)) = declarations {
            let mut hash = blake3::Hasher::new();
            for doc in [&raw, &loaded.effective] {
                for key in [
                    "auth_provider",
                    "model_providers",
                    "model",
                    "auth",
                    "grok_com_config",
                    "endpoints",
                ] {
                    hash.update(key.as_bytes());
                    if let Some(value) = doc.get(key) {
                        hash.update(value.to_string().as_bytes());
                    }
                    hash.update(&[0]);
                }
            }
            let digest = hash.finalize();
            let generation = previous
                .filter(|p| p.home == home && p.digest == digest)
                .unwrap_or_else(|| {
                    Arc::new(Generation {
                        home,
                        digest,
                        id: NEXT.fetch_add(1, Ordering::Relaxed),
                    })
                });
            loaded.login = verified_login(&raw, &loaded.effective, &generation);
            if let Some(models) = raw.get("model").and_then(toml::Value::as_table) {
                for (key, row) in models {
                    if let Some(binding) =
                        verified_model(&raw, &loaded.effective, &generation, key, row)
                    {
                        loaded.models.insert(key.clone(), binding);
                    }
                }
            }
            *current = Some(generation);
        }
        Ok(loaded)
    }
}

fn read_user() -> io::Result<(toml::Value, Option<PathBuf>)> {
    let Some((home, source)) = xai_dirs::resolve_grok_home_with_source() else {
        return Ok((toml::Value::Table(Default::default()), None));
    };
    let path = home.join(USER_CONFIG_FILENAME);
    let allowed = home.is_absolute()
        && !home
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        && (source == xai_dirs::GrokHomeSource::HomeDefault
            || std::env::current_dir().is_ok_and(|cwd| !home.starts_with(cwd)))
        && !home
            .ancestors()
            .any(|p| p.join(".git").symlink_metadata().is_ok());
    #[cfg(unix)]
    let open = unix::open;
    #[cfg(windows)]
    let open = windows::open;
    #[cfg(not(any(unix, windows)))]
    let open =
        |_: &Path| -> io::Result<(std::fs::File, bool)> { Err(io::ErrorKind::Unsupported.into()) };

    let (mut file, verified) = match allowed.then(|| open(&home)) {
        Some(Ok(opened)) => opened,
        // Ordinary settings retain the legacy loader's symlink compatibility.
        // Such a read can never authorize execution.
        _ => match open_settings_only(&path) {
            Ok(file) => (file, false),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok((toml::Value::Table(Default::default()), None));
            }
            Err(e) => return Err(e),
        },
    };
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut source = String::new();
    file.read_to_string(&mut source)?;
    let user = crate::loader::parse_toml_source(&path, &source)?;
    Ok((user, verified.then_some(home)))
}

fn open_settings_only(path: &Path) -> io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    options.read(true).open(path)
}

fn field<'a>(row: &'a toml::Value, key: &str) -> Option<&'a str> {
    row.get(key)?.as_str()
}

fn verified_model(
    raw: &toml::Value,
    effective: &toml::Value,
    generation: &Arc<Generation>,
    key: &str,
    row: &toml::Value,
) -> Option<VerifiedModelCommand> {
    let merged = effective.get("model")?.get(key)?;
    for k in [
        "model",
        "model_provider",
        "auth_provider",
        "api_key",
        "env_key",
        "base_url",
        "api_base_url",
        "auth_scheme",
        "api_backend",
        "query_params",
        "env_http_headers",
        "extra_headers",
        "mtls_cert_dir",
    ] {
        if merged.get(k) != row.get(k) {
            return None;
        }
    }
    let provider_id = field(row, "model_provider");
    let provider = match provider_id {
        Some(id) => {
            let p = raw.get("model_providers")?.get(id)?;
            if effective.get("model_providers")?.get(id)? != p {
                return None;
            }
            Some(p)
        }
        None => None,
    };
    // A model's own credentials suppress the provider's entire auth group,
    // including a helper that a cached row might still name.
    let own_env = row.get("env_key").is_some_and(|value| match value {
        toml::Value::String(name) => !name.is_empty(),
        toml::Value::Array(names) => names
            .iter()
            .any(|v| v.as_str().is_none_or(|s| !s.is_empty())),
        _ => true,
    });
    if row.get("auth_provider").is_none()
        && (field(row, "api_key").is_some_and(|k| !k.trim().is_empty()) || own_env)
    {
        return None;
    }
    let inherit = |k: &str| field(row, k).or_else(|| field(provider?, k));
    let base_url = inherit("base_url")?.trim();
    if base_url.is_empty() {
        return None;
    }
    let (name, definition) = if let Some(name) = inherit("auth_provider") {
        if name.starts_with("model_provider:") {
            return None;
        }
        let table = raw.get("auth_provider")?.get(name)?;
        if effective.get("auth_provider")?.get(name)? != table {
            return None;
        }
        (name.to_owned(), table)
    } else {
        let name = format!("model_provider:{}", provider_id?);
        if effective
            .get("auth_provider")
            .and_then(|t| t.get(&name))
            .is_some()
        {
            return None;
        }
        (name, provider?.get("auth")?)
    };
    Some(VerifiedModelCommand {
        generation: generation.clone(),
        name,
        model_key: key.to_owned(),
        model: field(row, "model").unwrap_or(key).to_owned(),
        base_url: base_url.to_owned(),
        api_base_url: inherit("api_base_url").map(str::to_owned),
        definition: definition.clone(),
    })
}

fn login_command(doc: &toml::Value) -> Option<&str> {
    doc.get("grok_com_config")
        .and_then(|v| v.get("auth_provider_command"))
        .or_else(|| doc.get("auth")?.get("auth_provider_command"))?
        .as_str()
}

fn verified_login(
    raw: &toml::Value,
    effective: &toml::Value,
    generation: &Arc<Generation>,
) -> Option<VerifiedLoginCommand> {
    let command = login_command(raw)?;
    if command.trim().is_empty() || login_command(effective)? != command {
        return None;
    }
    let endpoints = raw.get("endpoints");
    for key in [
        "models_base_url",
        "models_list_url",
        "models_endpoint",
        "cli_chat_proxy_base_url",
        "xai_api_base_url",
    ] {
        if endpoints.and_then(|e| e.get(key)) != effective.get("endpoints").and_then(|e| e.get(key))
        {
            return None;
        }
    }
    let endpoint = |k| field(endpoints?, k).map(str::to_owned);
    let models_base_url = endpoint("models_base_url");
    let models_list_url = endpoint("models_list_url").or_else(|| endpoint("models_endpoint"));
    let scope =
        blake3::hash(&serde_json::to_vec(&(command, &models_base_url, &models_list_url)).ok()?)
            .to_hex()
            .to_string();
    Some(VerifiedLoginCommand {
        generation: generation.clone(),
        command: command.to_owned(),
        models_base_url,
        models_list_url,
        scope,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const GLOBAL: &str = r#"
        [auth_provider.local]
        command = "printf local"
        [model_providers.gateway]
        base_url = "https://gateway.example/v1"
        auth_provider = "local"
        [model.chat]
        model_provider = "gateway"
        [auth]
        auth_provider_command = "printf alias"
        [grok_com_config]
        auth_provider_command = "printf explicit"
    "#;

    fn generation() -> Arc<Generation> {
        Arc::new(Generation {
            home: PathBuf::new(),
            id: 0,
            digest: blake3::hash(&[]),
        })
    }

    #[test]
    fn auth_provider_rejects_selectors_commands_and_destinations_from_other_layers() {
        let raw: toml::Value = toml::from_str(GLOBAL).unwrap();
        let generation = generation();
        let verify = |effective: &toml::Value, key: &str| {
            verified_model(
                &raw,
                effective,
                &generation,
                key,
                raw.get("model")?.get(key)?,
            )
        };
        let command = verify(&raw, "chat").unwrap();
        assert_eq!(command.name(), "local");
        assert_eq!(
            verified_login(&raw, &raw, &generation).unwrap().command(),
            "printf explicit"
        );
        for patch in [
            "[model.chat]\nmodel = 'other'",
            "[model.chat]\nmodel_provider = 'other'",
            "[model.chat]\nauth_provider = 'local'",
            "[model.chat]\nbase_url = 'https://other.example'",
            "[model.chat]\napi_base_url = 'https://other.example'",
            "[model_providers.gateway]\nbase_url = 'https://other.example'",
            "[auth_provider.local]\ncommand = 'printf other'",
            "[auth_provider.local]\nargs = []",
            "[auth_provider.local]\ncwd = '.'",
        ] {
            let layers = ConfigLayers {
                user: raw.clone(),
                user_requirements: Some(toml::from_str(patch).unwrap()),
                ..Default::default()
            };
            assert!(verify(&layers.effective_config_base(), "chat").is_none());
        }
        let layers = ConfigLayers {
            user: raw.clone(),
            managed: toml::from_str("[model.other]\nmodel_provider = 'gateway'").unwrap(),
            ..Default::default()
        };
        assert!(verify(&layers.effective_config_base(), "other").is_none());
        let managed_only = toml::Value::Table(Default::default());
        assert!(verified_login(&managed_only, &raw, &generation).is_none());
        let mut changed = raw.clone();
        crate::deep_merge_toml(
            &mut changed,
            &toml::from_str("[endpoints]\nmodels_base_url = 'https://other.example'").unwrap(),
        );
        assert!(verified_login(&raw, &changed, &generation).is_none());
    }

    #[test]
    fn auth_provider_campaigns_and_versions_cannot_install_references_or_login_commands() {
        for strip in [
            crate::config_override::PATCH_STRIP_KEYS,
            crate::config_override::CAMPAIGN_STRIP_KEYS,
        ] {
            let mut config = toml::Value::Table(Default::default());
            let patch = toml::from_str(&format!(
                "{GLOBAL}\n[model.chat-two]\nauth_provider = 'local'"
            ))
            .unwrap();
            crate::config_override::apply_patches(&mut config, [patch], strip);
            assert!(login_command(&config).is_none());
            for key in ["chat", "chat-two"] {
                let row = config.get("model").and_then(|t| t.get(key));
                assert!(row.and_then(|t| t.get("auth_provider")).is_none());
                assert!(row.and_then(|t| t.get("model_provider")).is_none());
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn auth_provider_open_requires_a_private_directory_and_regular_file_without_links() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("global");
        std::fs::create_dir(&home).unwrap();
        let config = home.join(USER_CONFIG_FILENAME);
        std::fs::write(&config, GLOBAL).unwrap();
        assert!(unix::open(&home).unwrap().1);
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(!unix::open(&home).unwrap().1);
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o770)).unwrap();
        assert!(!unix::open(&home).unwrap().1);
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
        let alias = root.path().join("alias");
        symlink(&home, &alias).unwrap();
        assert!(unix::open(&alias).is_err());
        let target = home.join("other");
        std::fs::rename(&config, &target).unwrap();
        symlink(&target, &config).unwrap();
        assert!(unix::open(&home).is_err());
    }
}
