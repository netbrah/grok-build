use crate::util::config::RemoteSettings;
use toml::Value as TomlValue;

/// Resolve whether ZDR users are allowed to use the product.
///
/// Precedence: requirements > env > config.toml > managed > remote settings > default (false).
pub fn resolve_zdr_access_enabled(
    requirements: Option<&TomlValue>,
    user: Option<&TomlValue>,
    managed: Option<&TomlValue>,
    remote: Option<&RemoteSettings>,
) -> bool {
    use crate::agent::config::BoolFlag;
    fn from_toml(v: Option<&TomlValue>) -> Option<bool> {
        v?.get("features")?.get("zdr_access_enabled")?.as_bool()
    }
    BoolFlag::env("GROK_ZDR_ACCESS_ENABLED")
        .requirement(from_toml(requirements))
        .config(from_toml(user))
        .managed(from_toml(managed))
        .feature_flag(remote.and_then(|r| r.zdr_access_enabled))
        .resolve()
        .value
}

pub(crate) fn turn_transient_retry_from_toml(v: Option<&TomlValue>) -> Option<bool> {
    v?.get("features")?.get("turn_transient_retry")?.as_bool()
}

/// Spawn-time kill switch: `[features] turn_transient_retry`, `GROK_TURN_TRANSIENT_RETRY`, remote key (below local), default on.
/// Loads local layers itself; call once per session.
pub(crate) fn resolve_turn_transient_retry(remote: Option<bool>) -> bool {
    let user_cfg = crate::config::load_effective_config().ok();
    // Merged (user, system, MDM last-wins) like the sibling resolvers, so an enterprise pin is not silently dropped
    let requirements = crate::config::load_merged_requirements();
    compose_turn_transient_retry(requirements.as_ref(), user_cfg.as_ref(), remote)
}

fn compose_turn_transient_retry(
    requirements: Option<&TomlValue>,
    user: Option<&TomlValue>,
    remote: Option<bool>,
) -> bool {
    use turn_transient_retry_from_toml as from_toml;
    crate::agent::config::resolve_turn_transient_retry(
        from_toml(requirements),
        /* cli          */ None,
        from_toml(user),
        /* managed: merged into the config layer by load_effective_config */ None,
        remote,
    )
    .value
}

pub use xai_grok_config::resolve_remote_fetch_enabled;

pub const REMOTE_FETCH_CONFIG_PATH: &str = "features.remote_fetch";
/// Built-in `remote_fetch` default when no layer (requirements, managed,
/// system managed, user) sets one. ZC-APEX-FEATURE-1 (apex-ayl.127): the
/// APEX zero-config deploy build starts fetch-less — a bare binary must not
/// egress to xAI for catalog/settings fetches; any layer pin still wins per
/// the walk below. Stock builds stay `true`.
#[cfg(feature = "apex-deploy")]
pub(crate) const REMOTE_FETCH_ENABLED_DEFAULT: bool = false;
#[cfg(not(feature = "apex-deploy"))]
pub(crate) const REMOTE_FETCH_ENABLED_DEFAULT: bool = true;

/// Keys whose dedicated resolver walks managed before user `config.toml`.
/// The effective merge lets the user file win for every other key.
pub const MANAGED_WINS_OVER_USER: &[&str] = &[REMOTE_FETCH_CONFIG_PATH];

fn remote_fetch_value(v: &TomlValue) -> Option<bool> {
    v.get("features")?.get("remote_fetch")?.as_bool()
}

/// This walks the layers first-match instead of using the plain effective-config merge, which puts the user layer over managed.
/// For this knob the management layer must win, so a user's stray `remote_fetch = true` cannot re-enable a deployment's "never fetch" decision.
fn remote_fetch_enabled_from_layers(layers: &crate::config::ConfigLayers) -> bool {
    // Exhaustive destructure (no `..`): a future layer must be slotted into the walk deliberately instead of silently keeping stale precedence `env_overlay` is deliberately NOT in the walk: the `GROK_CONFIG` overlay is soft, user-tier input, and this is an egress gate `campaigns` is excluded for the same reason: campaign patches are soft, dismissable overlays applied after the layer merge
    // Requirements are re-merged over campaigns for the same reason
    let crate::config::ConfigLayers {
        system_managed,
        managed,
        user,
        env_overlay: _,
        user_requirements,
        system_requirements,
        mdm_requirements,
        campaigns: _,
    } = layers;
    [
        mdm_requirements.as_ref(),
        system_requirements.as_ref(),
        user_requirements.as_ref(),
        Some(managed),
        Some(system_managed),
        Some(user),
    ]
    .into_iter()
    .flatten()
    .find_map(remote_fetch_value)
    .unwrap_or(REMOTE_FETCH_ENABLED_DEFAULT)
}
/// Err-arm fallback for [`resolve_remote_fetch_enabled`]: walks the independently loadable policy tiers in Ok-arm walk order.
/// Merged requirements come first (`load_merged_requirements` merges user, system, MDM with last-wins, matching the walk), then the managed tiers. A root-owned or synced managed-only pin thus survives a corrupt user layer.
/// The user `config.toml` tier stays fail-open: it is a preference, not deployment policy.
fn remote_fetch_enabled_from_policy_layers(
    merged_requirements: Option<&TomlValue>,
    managed: Option<&TomlValue>,
    system_managed: Option<&TomlValue>,
) -> bool {
    [merged_requirements, managed, system_managed]
        .into_iter()
        .flatten()
        .find_map(remote_fetch_value)
        .unwrap_or(REMOTE_FETCH_ENABLED_DEFAULT)
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConfigLayers;

    fn empty_layers() -> ConfigLayers {
        ConfigLayers {
            system_managed: TomlValue::Table(Default::default()),
            managed: TomlValue::Table(Default::default()),
            user: TomlValue::Table(Default::default()),
            user_requirements: None,
            system_requirements: None,
            mdm_requirements: None,
            ..Default::default()
        }
    }

    fn features_remote_fetch(v: bool) -> TomlValue {
        toml::from_str(&format!("[features]\nremote_fetch = {v}\n")).unwrap()
    }

    #[test]
    fn remote_fetch_defaults_to_true_when_absent() {
        // ZC-APEX-FEATURE-1 (apex-ayl.127): under `apex-deploy` the built-in
        // default flips to `false` (fetch-less zero-config deploy); the stock
        // build keeps `true`. Same code path, cfg-gated constant.
        #[cfg(not(feature = "apex-deploy"))]
        {
            assert!(remote_fetch_enabled_from_layers(&empty_layers()));
        }
        #[cfg(feature = "apex-deploy")]
        {
            assert!(!remote_fetch_enabled_from_layers(&empty_layers()));
        }
    }

    /// ZC-APEX-FEATURE-1 S-a (apex-ayl.127): NO config.toml at all — the
    /// built-in `remote_fetch` default applies and under `apex-deploy` it is
    /// `false`.
    #[cfg(feature = "apex-deploy")]
    #[test]
    fn zc_apex_s_a_remote_fetch_built_in_false_without_config() {
        assert!(!remote_fetch_enabled_from_layers(&empty_layers()));
    }

    /// ZC-APEX-FEATURE-1 S-c (apex-ayl.127): a config/managed
    /// `remote_fetch = true` wins over the built-in `false` — fleet control
    /// stays intact (managed-wins precedence unchanged).
    #[cfg(feature = "apex-deploy")]
    #[test]
    fn zc_apex_s_c_config_remote_fetch_true_wins_over_builtin_false() {
        let mut layers = empty_layers();
        layers.user = features_remote_fetch(true);
        assert!(
            remote_fetch_enabled_from_layers(&layers),
            "user remote_fetch=true must win over the built-in false"
        );
        let mut layers = empty_layers();
        layers.managed = features_remote_fetch(true);
        assert!(
            remote_fetch_enabled_from_layers(&layers),
            "managed remote_fetch=true must win over the built-in false"
        );
    }

    #[test]
    fn remote_fetch_reads_user_config() {
        let mut layers = empty_layers();
        layers.user = features_remote_fetch(false);
        assert!(!remote_fetch_enabled_from_layers(&layers));
    }

    #[test]
    fn remote_fetch_managed_overrides_user() {
        let mut layers = empty_layers();
        layers.user = features_remote_fetch(true);
        layers.managed = features_remote_fetch(false);
        assert!(
            !remote_fetch_enabled_from_layers(&layers),
            "managed=false must beat user=true"
        );

        // Both directions, proving precedence rather than AND-ing.
        layers.user = features_remote_fetch(false);
        layers.managed = features_remote_fetch(true);
        assert!(
            remote_fetch_enabled_from_layers(&layers),
            "managed=true must beat user=false"
        );
    }

    #[test]
    fn remote_fetch_requirements_pin_beats_managed_and_user() {
        let mut layers = empty_layers();
        layers.user = features_remote_fetch(true);
        layers.managed = features_remote_fetch(true);
        layers.user_requirements = Some(features_remote_fetch(false));
        assert!(
            !remote_fetch_enabled_from_layers(&layers),
            "requirements=false must beat managed and user"
        );

        layers.user = features_remote_fetch(false);
        layers.managed = features_remote_fetch(false);
        layers.user_requirements = Some(features_remote_fetch(true));
        assert!(
            remote_fetch_enabled_from_layers(&layers),
            "requirements=true must beat managed and user"
        );
    }

    #[test]
    fn remote_fetch_env_overlay_is_ignored_in_both_directions() {
        let mut layers = empty_layers();
        layers.user = features_remote_fetch(false);
        layers.env_overlay = Some(features_remote_fetch(true));
        assert!(!remote_fetch_enabled_from_layers(&layers));

        let mut layers = empty_layers();
        layers.env_overlay = Some(features_remote_fetch(false));
        // ZC-APEX-FEATURE-1 (apex-ayl.127): the env overlay is ignored either
        // way, so the result is exactly the built-in default (true in stock,
        // false under `apex-deploy`).
        assert_eq!(
            remote_fetch_enabled_from_layers(&layers),
            REMOTE_FETCH_ENABLED_DEFAULT,
            "env overlay must be ignored; the builtin default applies"
        );
    }

    #[test]
    fn remote_fetch_system_and_mdm_tiers_follow_the_walk() {
        // Within the managed tier: user-level managed_config.toml beats the system managed layer (mirrors effective_config merge order)
        // System managed still beats the user config
        let mut layers = empty_layers();
        layers.system_managed = features_remote_fetch(true);
        layers.managed = features_remote_fetch(false);
        assert!(!remote_fetch_enabled_from_layers(&layers));
        layers.managed = features_remote_fetch(true);
        layers.system_managed = features_remote_fetch(false);
        assert!(remote_fetch_enabled_from_layers(&layers));
        let mut layers = empty_layers();
        layers.user = features_remote_fetch(true);
        layers.system_managed = features_remote_fetch(false);
        assert!(!remote_fetch_enabled_from_layers(&layers));

        // Within the requirements tier: system beats user requirements, MDM beats both (mirrors requirements_layers apply order)
        let mut layers = empty_layers();
        layers.user_requirements = Some(features_remote_fetch(true));
        layers.system_requirements = Some(features_remote_fetch(false));
        assert!(!remote_fetch_enabled_from_layers(&layers));
        layers.mdm_requirements = Some(features_remote_fetch(true));
        assert!(remote_fetch_enabled_from_layers(&layers));
        layers.mdm_requirements = Some(features_remote_fetch(false));
        layers.system_requirements = Some(features_remote_fetch(true));
        assert!(!remote_fetch_enabled_from_layers(&layers));
    }

    #[test]
    fn remote_fetch_layer_load_failure_still_honors_policy_pins() {
        let off = features_remote_fetch(false);
        let on = features_remote_fetch(true);
        // Requirements pin survives, both directions.
        assert!(!remote_fetch_enabled_from_policy_layers(
            Some(&off),
            None,
            None
        ));
        assert!(remote_fetch_enabled_from_policy_layers(
            Some(&on),
            None,
            None
        ));
        // A pin living only in a managed tier survives too (root-owned system-managed-only and synced managed-only deployments)
        assert!(!remote_fetch_enabled_from_policy_layers(
            None,
            None,
            Some(&off)
        ));
        assert!(!remote_fetch_enabled_from_policy_layers(
            None,
            Some(&off),
            None
        ));
        // Precedence mirrors the Ok-arm walk: requirements > managed > system managed.
        assert!(remote_fetch_enabled_from_policy_layers(
            Some(&on),
            Some(&off),
            Some(&off)
        ));
        assert!(!remote_fetch_enabled_from_policy_layers(
            None,
            Some(&off),
            Some(&on)
        ));
        // ZC-APEX-FEATURE-1 (apex-ayl.127): genuinely absent policy falls back
        // to the built-in default (fail-open `true` in stock, fail-closed
        // `false` under `apex-deploy`).
        assert_eq!(
            remote_fetch_enabled_from_policy_layers(None, None, None),
            REMOTE_FETCH_ENABLED_DEFAULT,
            "genuinely absent policy falls back to the builtin default"
        );
    }
}

#[cfg(test)]
mod turn_transient_retry_toml_tests {
    use super::turn_transient_retry_from_toml;

    #[test]
    fn composition_orders_requirements_over_config_over_remote() {
        let t = |b: bool| -> toml::Value {
            let mut f = toml::map::Map::new();
            f.insert("turn_transient_retry".into(), toml::Value::Boolean(b));
            let mut root = toml::map::Map::new();
            root.insert("features".into(), toml::Value::Table(f));
            toml::Value::Table(root)
        };
        // requirements beat user config; config beats remote; remote beats default.
        assert!(!super::compose_turn_transient_retry(
            Some(&t(false)),
            Some(&t(true)),
            None
        ));
        assert!(!super::compose_turn_transient_retry(
            None,
            Some(&t(false)),
            Some(true)
        ));
        assert!(!super::compose_turn_transient_retry(
            None,
            None,
            Some(false)
        ));
        assert!(super::compose_turn_transient_retry(None, None, None));
    }

    #[test]
    fn reads_the_features_key_and_defaults_absent_to_none() {
        let v: toml::Value = toml::toml! { [features] turn_transient_retry = false }.into();
        assert_eq!(turn_transient_retry_from_toml(Some(&v)), Some(false));
        let empty: toml::Value = toml::toml! { [features] }.into();
        assert_eq!(turn_transient_retry_from_toml(Some(&empty)), None);
        assert_eq!(turn_transient_retry_from_toml(None), None);
    }
}

/// MA-3 v2 multi-agent gate, feature tier (registry row `multi_agent_v2`,
/// ships dark): requirements pin > `GROK_MULTI_AGENT_V2` > `[features]
/// multi_agent_v2` > default (false). No remote tier (spec Q1.1 `remote:
/// None`). Resolved once per session at spawn into the rebuild spec, like
/// the sibling feature booleans; the per-model row conjunct is evaluated at
/// build time (`session::agent_rebuild::native_agents_enabled_for`).
pub(crate) fn resolve_multi_agent_v2_feature() -> bool {
    use crate::agent::config::{Feature, FeatureSources};
    let user_cfg = crate::config::load_effective_config().ok();
    let requirements = crate::config::load_merged_requirements();
    let env = FeatureSources::from_process_env(Feature::MultiAgentV2).env;
    compose_multi_agent_v2_feature(requirements.as_ref(), user_cfg.as_ref(), env)
}

fn compose_multi_agent_v2_feature(
    requirements: Option<&TomlValue>,
    user: Option<&TomlValue>,
    env: Option<bool>,
) -> bool {
    use crate::agent::config::{Feature, FeatureSources};
    let feature = Feature::MultiAgentV2;
    let from_toml = |v: Option<&TomlValue>| -> Option<bool> {
        v?.get("features")?.get(feature.key())?.as_bool()
    };
    feature
        .resolve(FeatureSources {
            pin: from_toml(requirements),
            env,
            config: from_toml(user),
            // No remote tier: spec Q1.1 `remote: None`.
            remote: None,
        })
        .value
}

#[cfg(test)]
mod multi_agent_v2_feature_tests {
    use super::compose_multi_agent_v2_feature;

    fn features_toml(v: bool) -> toml::Value {
        toml::from_str(&format!("[features]\nmulti_agent_v2 = {v}\n")).unwrap()
    }

    /// MA-3 spec G2: the precedence test MUST assert pin-beats-env.
    #[test]
    fn precedence_pin_over_env_over_config_over_default_dark() {
        // Absent everywhere: ships dark.
        assert!(!compose_multi_agent_v2_feature(None, None, None));
        // config tier enables.
        assert!(compose_multi_agent_v2_feature(
            None,
            Some(&features_toml(true)),
            None
        ));
        // env beats config (both directions).
        assert!(compose_multi_agent_v2_feature(
            None,
            Some(&features_toml(false)),
            Some(true)
        ));
        assert!(!compose_multi_agent_v2_feature(
            None,
            Some(&features_toml(true)),
            Some(false)
        ));
        // pin beats env (both directions).
        assert!(compose_multi_agent_v2_feature(
            Some(&features_toml(true)),
            None,
            Some(false)
        ));
        assert!(!compose_multi_agent_v2_feature(
            Some(&features_toml(false)),
            None,
            Some(true)
        ));
    }
}

/// Opt-in OpenAI Responses WebSocket v2 transport gate (registry row
/// `responses_websocket_v2`, default off):
/// requirements pin > `GROK_RESPONSES_WEBSOCKET_V2` > `[features] responses_websocket_v2` > default (false).
pub(crate) fn resolve_responses_websocket_v2_feature() -> bool {
    use crate::agent::config::{Feature, FeatureSources};
    let user_cfg = crate::config::load_effective_config().ok();
    let requirements = crate::config::load_merged_requirements();
    let env = FeatureSources::from_process_env(Feature::ResponsesWebsocketV2).env;
    compose_responses_websocket_v2_feature(requirements.as_ref(), user_cfg.as_ref(), env)
}

fn compose_responses_websocket_v2_feature(
    requirements: Option<&TomlValue>,
    user: Option<&TomlValue>,
    env: Option<bool>,
) -> bool {
    use crate::agent::config::{Feature, FeatureSources};
    let feature = Feature::ResponsesWebsocketV2;
    let from_toml = |v: Option<&TomlValue>| -> Option<bool> {
        v?.get("features")?.get(feature.key())?.as_bool()
    };
    feature
        .resolve(FeatureSources {
            pin: from_toml(requirements),
            env,
            config: from_toml(user),
            remote: None,
        })
        .value
}

/// Resolve rollout-configurable Responses WebSocket v2 settings from the
/// `[features] responses_websocket_v2` flag and optional `[responses_ws]` timing overrides.
pub(crate) fn resolve_responses_ws_config() -> xai_grok_sampler::ResponsesWsConfig {
    use crate::agent::config::{Feature, FeatureSources};
    let user_cfg = crate::config::load_effective_config().ok();
    let requirements = crate::config::load_merged_requirements();
    let env = FeatureSources::from_process_env(Feature::ResponsesWebsocketV2).env;
    compose_responses_ws_config(requirements.as_ref(), user_cfg.as_ref(), env)
}

fn compose_responses_ws_config(
    requirements: Option<&TomlValue>,
    user: Option<&TomlValue>,
    env: Option<bool>,
) -> xai_grok_sampler::ResponsesWsConfig {
    let mut cfg = xai_grok_sampler::ResponsesWsConfig {
        enabled: compose_responses_websocket_v2_feature(requirements, user, env),
        ..Default::default()
    };
    let Some(table) = user.and_then(|v| v.get("responses_ws")).and_then(|v| v.as_table()) else {
        return cfg;
    };
    let read_u64 = |key: &str| table.get(key).and_then(|v| v.as_integer()).and_then(|n| u64::try_from(n).ok());
    let read_u32 = |key: &str| table.get(key).and_then(|v| v.as_integer()).and_then(|n| u32::try_from(n).ok());
    if let Some(v) = table.get("prewarm_enabled").and_then(|v| v.as_bool()) {
        cfg.prewarm_enabled = v;
    }
    if let Some(v) = read_u64("connect_timeout_ms") {
        cfg.connect_timeout_ms = v;
    }
    if let Some(v) = read_u64("turn_connect_wait_ms") {
        cfg.turn_connect_wait_ms = v;
    }
    if let Some(v) = read_u64("idle_close_ms") {
        cfg.idle_close_ms = v;
    }
    if let Some(v) = read_u64("tool_wait_idle_close_ms") {
        cfg.tool_wait_idle_close_ms = v;
    }
    if let Some(v) = read_u64("ping_interval_ms") {
        cfg.ping_interval_ms = v;
    }
    if let Some(v) = read_u32("max_transport_failures") {
        cfg.max_transport_failures = v;
    }
    if let Some(v) = read_u32("max_ws_creates_per_turn") {
        cfg.max_ws_creates_per_turn = v;
    }
    cfg
}

#[cfg(test)]
mod responses_websocket_v2_feature_tests {
    use super::{compose_responses_websocket_v2_feature, compose_responses_ws_config};

    fn features_toml(v: bool) -> toml::Value {
        toml::from_str(&format!("[features]\nresponses_websocket_v2 = {v}\n")).unwrap()
    }

    #[test]
    fn responses_websocket_v2_defaults_dark_and_respects_pin_over_env_over_config() {
        assert!(!compose_responses_websocket_v2_feature(None, None, None));
        assert!(compose_responses_websocket_v2_feature(
            None,
            Some(&features_toml(true)),
            None
        ));
        assert!(compose_responses_websocket_v2_feature(
            None,
            Some(&features_toml(false)),
            Some(true)
        ));
        assert!(!compose_responses_websocket_v2_feature(
            None,
            Some(&features_toml(true)),
            Some(false)
        ));
        assert!(compose_responses_websocket_v2_feature(
            Some(&features_toml(true)),
            None,
            Some(false)
        ));
        assert!(!compose_responses_websocket_v2_feature(
            Some(&features_toml(false)),
            None,
            Some(true)
        ));
    }

    #[test]
    fn responses_websocket_v2_rollout_timings_merge_from_toml() {
        let doc: toml::Value = toml::from_str(
            r#"
[features]
responses_websocket_v2 = true

[responses_ws]
prewarm_enabled = true
connect_timeout_ms = 9000
turn_connect_wait_ms = 2000
idle_close_ms = 120000
tool_wait_idle_close_ms = 450000
ping_interval_ms = 15000
max_transport_failures = 3
max_ws_creates_per_turn = 4
"#,
        )
        .unwrap();
        let cfg = compose_responses_ws_config(None, Some(&doc), None);
        assert!(cfg.enabled);
        assert!(cfg.prewarm_enabled);
        assert_eq!(cfg.connect_timeout_ms, 9_000);
        assert_eq!(cfg.turn_connect_wait_ms, 2_000);
        assert_eq!(cfg.idle_close_ms, 120_000);
        assert_eq!(cfg.tool_wait_idle_close_ms, 450_000);
        assert_eq!(cfg.ping_interval_ms, 15_000);
        assert_eq!(cfg.max_transport_failures, 3);
        assert_eq!(cfg.max_ws_creates_per_turn, 4);

        // Pin off disables transport even if user enabled it.
        let pinned_off = compose_responses_ws_config(Some(&features_toml(false)), Some(&doc), None);
        assert!(!pinned_off.enabled);
    }
}

/// Opt-in Layer 4A agent teams gate (`agent_teams`, default off):
/// requirements pin > `GROK_AGENT_TEAMS` > `[features] agent_teams` > default (false).
/// No remote tier (`remote: None`). Never re-enables `multi_agent_v2` by default.
pub(crate) fn resolve_agent_teams_feature() -> bool {
    use crate::agent::config::{Feature, FeatureSources};
    let user_cfg = crate::config::load_effective_config().ok();
    let requirements = crate::config::load_merged_requirements();
    let env = FeatureSources::from_process_env(Feature::AgentTeams).env;
    compose_agent_teams_feature(requirements.as_ref(), user_cfg.as_ref(), env)
}

fn compose_agent_teams_feature(
    requirements: Option<&TomlValue>,
    user: Option<&TomlValue>,
    env: Option<bool>,
) -> bool {
    use crate::agent::config::{Feature, FeatureSources};
    let feature = Feature::AgentTeams;
    let from_toml = |v: Option<&TomlValue>| -> Option<bool> {
        v?.get("features")?.get(feature.key())?.as_bool()
    };
    feature
        .resolve(FeatureSources {
            pin: from_toml(requirements),
            env,
            config: from_toml(user),
            remote: None,
        })
        .value
}

#[cfg(test)]
mod agent_teams_feature_tests {
    use super::compose_agent_teams_feature;

    fn features_toml(v: bool) -> toml::Value {
        toml::from_str(&format!("[features]\nagent_teams = {v}\n")).unwrap()
    }

    #[test]
    fn agent_teams_defaults_dark_and_respects_pin_over_env_over_config() {
        assert!(!compose_agent_teams_feature(None, None, None));
        assert!(compose_agent_teams_feature(
            None,
            Some(&features_toml(true)),
            None
        ));
        assert!(compose_agent_teams_feature(
            None,
            Some(&features_toml(false)),
            Some(true)
        ));
        assert!(!compose_agent_teams_feature(
            None,
            Some(&features_toml(true)),
            Some(false)
        ));
        assert!(compose_agent_teams_feature(
            Some(&features_toml(true)),
            Some(&features_toml(false)),
            Some(false)
        ));
        assert!(!compose_agent_teams_feature(
            Some(&features_toml(false)),
            Some(&features_toml(true)),
            Some(true)
        ));
    }
}
