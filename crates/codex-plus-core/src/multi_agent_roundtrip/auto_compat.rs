use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::gateway::{accounts, key_pool, opencode};
use crate::settings::{RelayProfile, RelayProtocol};

use super::{RoundtripFingerprint, RoundtripStore, launch};

pub(super) fn eligible(relay: &RelayProfile) -> bool {
    relay.protocol == RelayProtocol::Responses
        && !relay.subagent_compat
        && !crate::protocol_proxy::upstream_rejects_custom_tools(relay)
        // 这些上游改写配置里的端点或凭据，旧探针指纹不足以核实真实身份。
        && !crate::official_login::member_uses_official_login_transport(relay)
        && accounts::relay_account_kind(relay).is_none()
        && opencode::plan_of(&relay.base_url).is_none()
        && opencode::plan_of(&relay.upstream_base_url).is_none()
        && !crate::extension_gateway::builtin_replaced("builtin:auth-headers")
}

pub(super) fn key_enabled(
    gateway: &crate::gateway::store::GatewaySettings,
    relay: &RelayProfile,
    key_id: &str,
    model: &str,
) -> bool {
    let Some(provider) = gateway.provider(&relay.id) else {
        return false;
    };
    key_pool::expand_keys(&provider.relay).into_iter().any(|candidate| {
        let id = candidate.key.key_id.as_str();
        let matches = id == key_id
            || (id == key_pool::PRIMARY_KEY_ID && candidate.relay.api_key.trim() == relay.api_key.trim());
        matches && provider.credentials.settings.get(id).is_none_or(|settings| !settings.disabled && settings.allows_model(model))
    })
}

pub(crate) async fn applies(relay: &RelayProfile, key_id: &str, model: &str, saved_app: &str) -> bool {
    if !eligible(relay) {
        return false;
    }
    let state = crate::paths::default_app_state_dir();
    let Some(verified) = RoundtripStore::new(&state).rewrite_fingerprint(&relay.id, model) else {
        return false;
    };
    // 单 Key 在路由里叫 primary，验证存用户看到的标识；多 Key 必须匹配实际候选标识。
    let keys;
    let key_id = if key_id == key_pool::PRIMARY_KEY_ID {
        keys = crate::gateway::apply::provider_keys(relay);
        keys.first().map_or("", |key| key.id.as_str())
    } else {
        key_id
    };
    let current = RoundtripFingerprint::for_relay(relay, key_id, &verified.cli_version);
    if verified.cli_version.is_empty() || current != verified {
        return false;
    }
    let saved_app = saved_app.to_owned();
    tokio::task::spawn_blocking(move || current_cli(&saved_app) == Some(verified.cli_version))
        .await
        .unwrap_or(false)
}

struct CliPath {
    checked: Instant,
    saved_app: String,
    override_path: Option<OsString>,
    path: Option<PathBuf>,
}

fn current_cli(saved_app: &str) -> Option<String> {
    static CLI: Mutex<Option<CliPath>> = Mutex::new(None);
    let override_path = std::env::var_os("CODEX_CLI_PATH");
    let path = {
        let mut cache = CLI.lock().unwrap_or_else(|error| error.into_inner());
        if cache.as_ref().is_none_or(|cached| {
            cached.saved_app != saved_app
                || cached.override_path != override_path
                || cached.checked.elapsed() >= Duration::from_secs(5)
                || cached.path.as_ref().is_some_and(|path| !path.is_file())
        }) {
            *cache = Some(CliPath {
                checked: Instant::now(),
                saved_app: saved_app.to_owned(),
                override_path,
                path: launch::resolve_cli_with_saved(saved_app),
            });
        }
        cache.as_ref()?.path.clone()?
    };
    crate::codex_cli_version::version_of(&path)
}
