use indexmap::IndexMap;
use xai_grok_shell_base::provider::ProviderConfig;

pub(crate) fn inject_proxy_headers(
    headers: &mut IndexMap<String, String>,
    client_version: Option<&str>,
    provider: &ProviderConfig,
    base_url: &str,
) {
    super::config::inject_route_headers(headers, provider, base_url);
    if !provider.permits_header("x-grok-client-version", base_url) {
        return;
    }
    for (name, value) in [
        (
            "x-grok-client-version",
            client_version
                .unwrap_or(xai_grok_version::VERSION)
                .to_owned(),
        ),
        (
            "x-grok-client-identifier",
            crate::http::process_client_identifier(),
        ),
    ] {
        if !headers.keys().any(|key| key.eq_ignore_ascii_case(name)) {
            headers.insert(name.to_owned(), value);
        }
    }
}
