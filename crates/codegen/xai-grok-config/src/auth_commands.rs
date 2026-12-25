//! Executable settings are capabilities, never part of deserialized config.
//! The ordinary layer merge can withhold a binding but cannot create one.
use std::collections::BTreeMap;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use crate::effective_config::{CampaignOverlay, CampaignSources, cached_remote_campaigns};
use crate::{
    ConfigLayers, USER_CONFIG_FILENAME, apply_version_overrides_with_registered,
    expand_env_vars_in_toml,
};

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

struct Generation {
    home: PathBuf,
    digest: blake3::Hash,
    id: u64,
}

#[derive(Default)]
struct Generations {
    models: BTreeMap<String, Arc<Generation>>,
    login: Option<Arc<Generation>>,
    // The pre-sandbox refresher and CLI login start from a disk-only snapshot.
    disk_login: Option<Arc<Generation>>,
}

static CURRENT: LazyLock<Mutex<Generations>> = LazyLock::new(Default::default);

impl Generation {
    fn for_binding(
        home: &Path,
        previous: Option<&Arc<Self>>,
        binding: impl serde::Serialize,
    ) -> Option<Arc<Self>> {
        use std::sync::atomic::{AtomicU64, Ordering};

        static NEXT: AtomicU64 = AtomicU64::new(1);
        let digest = blake3::hash(&serde_json::to_vec(&binding).ok()?);
        if let Some(old) = previous.filter(|g| g.home == home && g.digest == digest) {
            return Some(old.clone());
        }
        Some(Arc::new(Self {
            home: home.to_owned(),
            digest,
            id: NEXT.fetch_add(1, Ordering::Relaxed),
        }))
    }

    fn matches_home(&self) -> bool {
        xai_dirs::resolve_grok_home().as_deref() == Some(&self.home)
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
        self.generation.matches_home()
            && Self::is_current_generation(&self.model_key, self.generation.id)
    }

    /// Token slots from different models can have different live generations.
    pub fn is_current_generation(model_key: &str, generation: u64) -> bool {
        CURRENT
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .models
            .get(model_key)
            .is_some_and(|g| g.id == generation)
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
        let current = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
        self.generation.matches_home()
            && [&current.login, &current.disk_login]
                .into_iter()
                .any(|slot| {
                    slot.as_ref()
                        .is_some_and(|g| Arc::ptr_eq(g, &self.generation))
                })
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
        Self::load_with(None)
    }

    /// The watcher also diffs the global layer, before campaigns or managed
    /// settings. Both snapshots must refer to the same file read.
    pub fn load_with_global() -> io::Result<(Self, toml::Value)> {
        let mut global = toml::Value::Table(Default::default());
        let loaded = Self::load_with(Some(&mut global))?;
        Ok((loaded, global))
    }

    /// One-shot commands need login, but cannot authorize model helpers or
    /// replace the effective config's live generations.
    pub fn load_disk_only() -> io::Result<Self> {
        let mut current = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
        let previous = current.disk_login.take();
        let (layers, declarations) = read_layers(None)?;
        let effective = layers.effective_config_disk_only();
        let login = declarations
            .and_then(|(home, raw)| verified_login(&raw, &effective, &home, previous.as_ref()));
        current.disk_login = login.as_ref().map(|login| login.generation.clone());
        Ok(Self {
            effective,
            login,
            models: BTreeMap::new(),
        })
    }

    pub fn model_commands(&self) -> &BTreeMap<String, VerifiedModelCommand> {
        &self.models
    }
    pub fn login_command(&self) -> Option<&VerifiedLoginCommand> {
        self.login.as_ref()
    }

    pub fn revoke(&self) {
        let mut current = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(command) = &self.login {
            if current
                .login
                .as_ref()
                .is_some_and(|g| Arc::ptr_eq(g, &command.generation))
            {
                current.login = None;
                current.disk_login = None;
            } else if current
                .disk_login
                .as_ref()
                .is_some_and(|g| Arc::ptr_eq(g, &command.generation))
            {
                current.disk_login = None;
            }
        }
        current.models.retain(|key, g| {
            self.models
                .get(key)
                .is_none_or(|command| !Arc::ptr_eq(g, &command.generation))
        });
    }

    fn load_with(global: Option<&mut toml::Value>) -> io::Result<Self> {
        let mut current = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
        // Failed reads and lost trust revoke all outstanding handles, even
        // when a later read restores the same file.
        let previous = std::mem::take(&mut *current);
        let (layers, declarations) = read_layers(global)?;
        let effective = CampaignOverlay::new(
            &layers,
            &CampaignSources::from_process(cached_remote_campaigns()),
        )
        .effective;
        let mut loaded = Self {
            effective,
            models: BTreeMap::new(),
            login: None,
        };
        if let Some((home, raw)) = declarations {
            loaded.login = verified_login(&raw, &loaded.effective, &home, previous.login.as_ref());
            if let Some(command) = &loaded.login {
                current.login = Some(command.generation.clone());
                current.disk_login = previous
                    .disk_login
                    .filter(|disk| disk.home == home && disk.digest == command.generation.digest);
            }
            if let Some(models) = raw.get("model").and_then(toml::Value::as_table) {
                for (key, row) in models {
                    if let Some(binding) = verified_model(
                        &raw,
                        &loaded.effective,
                        &home,
                        previous.models.get(key),
                        key,
                        row,
                    ) {
                        current
                            .models
                            .insert(key.clone(), binding.generation.clone());
                        loaded.models.insert(key.clone(), binding);
                    }
                }
            }
        }
        Ok(loaded)
    }
}

fn read_layers(
    global: Option<&mut toml::Value>,
) -> io::Result<(ConfigLayers, Option<(PathBuf, toml::Value)>)> {
    let (mut user, trusted_home) = read_user()?;
    let declarations = trusted_home.map(|home| (home, user.clone()));
    expand_env_vars_in_toml(&mut user);
    apply_version_overrides_with_registered(&mut user)?;
    if let Some(global) = global {
        global.clone_from(&user);
    }
    Ok((ConfigLayers::load_with_user(user)?, declarations))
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
        && match source {
            xai_dirs::GrokHomeSource::HomeDefault => home.join(".git").symlink_metadata().is_err(),
            xai_dirs::GrokHomeSource::EnvOverride => {
                std::env::current_dir().is_ok_and(|cwd| !home.starts_with(cwd))
                    && !home
                        .ancestors()
                        .any(|p| p.join(".git").symlink_metadata().is_ok())
            }
        };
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

fn route_fields(row: &toml::Value) -> BTreeMap<&'static str, &toml::Value> {
    [
        "model",
        "model_provider",
        "auth_provider",
        "auth",
        "api_key",
        "env_key",
        "base_url",
        "api_base_url",
        "auth_scheme",
        "api_backend",
        "route_profile",
        "query_params",
        "env_http_headers",
        "extra_headers",
        "mtls_cert_dir",
    ]
    .into_iter()
    .filter_map(|k| Some((k, row.get(k)?)))
    .collect()
}

fn endpoint_fields(doc: &toml::Value) -> Option<BTreeMap<&'static str, &str>> {
    let mut endpoints = BTreeMap::new();
    for key in [
        "models_base_url",
        "models_list_url",
        "models_endpoint",
        "cli_chat_proxy_base_url",
        "xai_api_base_url",
    ] {
        if let Some(value) = doc.get("endpoints").and_then(|e| e.get(key)) {
            endpoints.insert(key, value.as_str()?);
        }
    }
    Some(endpoints)
}

fn inherited_route<'a>(
    endpoints: &BTreeMap<&str, &'a str>,
    key: &'a str,
    api_override: Option<&'a str>,
) -> Option<(&'a str, &'a str, Option<&'a str>)> {
    let base = endpoints.get("models_base_url").copied();
    let list = endpoints
        .get("models_list_url")
        .or_else(|| endpoints.get("models_endpoint"));
    let proxy = endpoints
        .get("cli_chat_proxy_base_url")
        .copied()
        .filter(|url| !url.trim().is_empty());
    let row = xai_grok_models::default_model_rows()
        .iter()
        .find(|row| row.id.as_deref().unwrap_or(&row.model) == key);
    if base.is_some() || list.is_some() || row.is_none() {
        return Some((key, base.or(proxy)?, api_override));
    }
    let row = row?;
    let proxy = proxy.unwrap_or(crate::MODEL_PROXY_BASE_URL_DEFAULT);
    let api = endpoints
        .get("xai_api_base_url")
        .copied()
        .unwrap_or(crate::MODEL_API_BASE_URL_DEFAULT);
    Some((
        &row.model,
        row.base_url.as_deref().unwrap_or(proxy),
        api_override.or_else(|| row.base_url.is_none().then_some(api)),
    ))
}

// Only the verified user file and the embedded catalog can authorize a route.
// Include environment defaults when checking the actual destination, never
// when choosing the trusted one. The shell also checks the hydrated row.
fn verified_inherited_route<'a>(
    raw: &'a toml::Value,
    effective: &toml::Value,
    key: &'a str,
    api_override: Option<&'a str>,
) -> Option<(&'a str, &'a str, Option<&'a str>)> {
    let trusted = inherited_route(&endpoint_fields(raw)?, key, api_override)?;
    let defaults = [
        (
            "models_base_url",
            xai_grok_env::env_string("GROK_MODELS_BASE_URL"),
        ),
        (
            "models_list_url",
            xai_grok_env::env_string("GROK_MODELS_LIST_URL"),
        ),
        (
            "cli_chat_proxy_base_url",
            std::env::var("GROK_CLI_CHAT_PROXY_BASE_URL").ok(),
        ),
        (
            "xai_api_base_url",
            std::env::var("GROK_XAI_API_BASE_URL").ok(),
        ),
    ];
    let mut merged = endpoint_fields(effective)?;
    for (name, value) in &defaults {
        if let Some(value) = value {
            merged.entry(*name).or_insert(value);
        }
    }
    (inherited_route(&merged, key, api_override)? == trusted).then_some(trusted)
}

fn verified_model(
    raw: &toml::Value,
    effective: &toml::Value,
    home: &Path,
    previous: Option<&Arc<Generation>>,
    key: &str,
    row: &toml::Value,
) -> Option<VerifiedModelCommand> {
    let route = route_fields(row);
    if route != route_fields(effective.get("model")?.get(key)?) {
        return None;
    }
    let provider_id = field(row, "model_provider");
    let provider = match provider_id {
        Some(id) => {
            let p = raw.get("model_providers")?.get(id)?;
            if route_fields(effective.get("model_providers")?.get(id)?) != route_fields(p) {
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
    let api_override = inherit("api_base_url");
    let (default_model, base_url, api_base_url) = match inherit("base_url") {
        Some(url) => (key, url, api_override),
        None => verified_inherited_route(raw, effective, key, api_override)?,
    };
    let model = field(row, "model").unwrap_or(default_model);
    let base_url = base_url.trim();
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
        generation: Generation::for_binding(
            home,
            previous,
            (
                key,
                &name,
                definition,
                route,
                provider.map(route_fields),
                model,
                base_url,
                api_base_url,
            ),
        )?,
        name,
        model_key: key.to_owned(),
        model: model.to_owned(),
        base_url: base_url.to_owned(),
        api_base_url: api_base_url.map(str::to_owned),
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
    home: &Path,
    previous: Option<&Arc<Generation>>,
) -> Option<VerifiedLoginCommand> {
    let command = login_command(raw)?;
    if command.trim().is_empty() || login_command(effective)? != command {
        return None;
    }
    let endpoints = endpoint_fields(raw)?;
    if endpoints != endpoint_fields(effective)? {
        return None;
    }
    let endpoint = |k: &str| endpoints.get(k).copied().map(str::to_owned);
    let models_base_url = endpoint("models_base_url");
    let models_list_url = endpoint("models_list_url").or_else(|| endpoint("models_endpoint"));
    let scope =
        blake3::hash(&serde_json::to_vec(&(command, &models_base_url, &models_list_url)).ok()?)
            .to_hex()
            .to_string();
    Some(VerifiedLoginCommand {
        generation: Generation::for_binding(home, previous, (command, &endpoints))?,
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

    #[test]
    fn auth_provider_rejects_selectors_commands_and_destinations_from_other_layers() {
        let raw: toml::Value = toml::from_str(GLOBAL).unwrap();
        let home = Path::new("");
        let verify = |effective: &toml::Value, key: &str| {
            verified_model(
                &raw,
                effective,
                home,
                None,
                key,
                raw.get("model")?.get(key)?,
            )
        };
        let command = verify(&raw, "chat").unwrap();
        assert_eq!(command.name(), "local");
        assert_eq!(
            verified_login(&raw, &raw, home, None).unwrap().command(),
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
        assert!(verified_login(&managed_only, &raw, home, None).is_none());
        let mut changed = raw.clone();
        crate::deep_merge_toml(
            &mut changed,
            &toml::from_str("[endpoints]\nmodels_base_url = 'https://other.example'").unwrap(),
        );
        assert!(verified_login(&raw, &changed, home, None).is_none());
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
