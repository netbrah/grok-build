//! `grok mcp login <name>`: resolves a configured remote MCP server and runs the terminal login for it.

use std::path::Path;

use indexmap::IndexMap;
use xai_grok_mcp::login_cli::{LoginTarget, run_cli_login};
use xai_grok_mcp::oauth::LoginOpts;
pub use xai_grok_mcp::oauth::LoginOutcome;

use crate::util::config::{McpServerConfig, McpServerTransportConfig};

/// Why a server name cannot be logged in to. Messages are printed as-is.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LoginResolveError {
    #[error("MCP server '{name}' not found.")]
    NotFound {
        name: String,
        available: Vec<String>,
    },
    #[error(
        "MCP server '{0}' is a local (stdio) server; OAuth login only applies to http or sse servers."
    )]
    NotRemote(String),
    #[error(
        "MCP server '{name}' sends its own credentials ({how}), so OAuth login does not apply. Remove that setting to log in with OAuth."
    )]
    ConfiguredAuth { name: String, how: &'static str },
    #[error("MCP server '{name}' is blocked by organization policy: {reason}")]
    Blocked { name: String, reason: String },
}

/// Picks the server out of the merged config and checks that OAuth login applies to it.
pub fn resolve_login_target(
    servers: &IndexMap<String, (McpServerConfig, &'static str)>,
    name: &str,
) -> Result<LoginTarget, LoginResolveError> {
    let Some((config, _scope)) = servers.get(name) else {
        return Err(LoginResolveError::NotFound {
            name: name.to_string(),
            available: servers.keys().cloned().collect(),
        });
    };
    let McpServerTransportConfig::StreamableHttp {
        url,
        bearer_token_env_var,
        bearer_token_file,
        headers,
        ..
    } = &config.transport
    else {
        return Err(LoginResolveError::NotRemote(name.to_string()));
    };
    let how = if bearer_token_env_var.is_some() {
        Some("bearer_token_env_var")
    } else if bearer_token_file.is_some() {
        Some("bearer_token_file")
    } else if headers
        .as_ref()
        .is_some_and(|h| h.keys().any(|k| k.eq_ignore_ascii_case("authorization")))
    {
        Some("an Authorization header")
    } else {
        None
    };
    if let Some(how) = how {
        return Err(LoginResolveError::ConfiguredAuth {
            name: name.to_string(),
            how,
        });
    }
    Ok(LoginTarget {
        name: name.to_string(),
        url: crate::config::expand_env_vars_in_string(url),
        byo: config.oauth_config(),
    })
}

/// Runs the login on the real stdin and stdout.
pub async fn run_login_command(cwd: &Path, name: &str) -> Result<LoginOutcome, LoginResolveError> {
    let servers = crate::util::config::load_mcp_server_configs_with_project(cwd);
    let target = resolve_login_target(&servers, name)?;
    if let Some(reason) = crate::mcp_doctor::policy_blocked_servers(cwd).get(name) {
        return Err(LoginResolveError::Blocked {
            name: name.to_string(),
            reason: reason.to_string(),
        });
    }
    let mut stdout = std::io::stdout();
    let stdin = tokio::io::BufReader::new(tokio::io::stdin());
    Ok(run_cli_login(&target, LoginOpts::default(), stdin, &mut stdout).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn servers(entries: &[(&str, &str)]) -> IndexMap<String, (McpServerConfig, &'static str)> {
        entries
            .iter()
            .map(|(name, toml_src)| {
                let config: McpServerConfig = toml::from_str(toml_src).expect("valid test config");
                ((*name).to_string(), (config, "user"))
            })
            .collect()
    }

    #[test]
    fn resolves_an_http_server_with_its_url() {
        let map = servers(&[("docs", r#"url = "https://mcp.example.com/mcp""#)]);
        let target = resolve_login_target(&map, "docs").unwrap();
        assert_eq!(target.name, "docs");
        assert_eq!(target.url, "https://mcp.example.com/mcp");
        assert!(target.byo.is_none());
    }

    #[test]
    fn an_sse_server_is_remote_too() {
        let map = servers(&[(
            "live",
            "url = \"https://mcp.example.com/sse\"\ntype = \"sse\"",
        )]);
        assert!(resolve_login_target(&map, "live").is_ok());
    }

    #[test]
    fn passes_a_configured_oauth_client_through() {
        let map = servers(&[(
            "byo",
            "url = \"https://mcp.example.com/mcp\"\noauth_client_id = \"my-client\"\noauth_scopes = [\"read\"]",
        )]);
        let byo = resolve_login_target(&map, "byo")
            .unwrap()
            .byo
            .expect("byo client");
        assert_eq!(byo.client_id.as_deref(), Some("my-client"));
        assert_eq!(byo.scopes, Some(vec!["read".to_string()]));
    }

    #[test]
    fn unknown_name_lists_what_exists() {
        let map = servers(&[("docs", r#"url = "https://mcp.example.com/mcp""#)]);
        assert_eq!(
            resolve_login_target(&map, "nope").err(),
            Some(LoginResolveError::NotFound {
                name: "nope".into(),
                available: vec!["docs".into()],
            })
        );
    }

    #[test]
    fn a_stdio_server_is_refused_clearly() {
        let map = servers(&[("local", r#"command = "my-server""#)]);
        let err = resolve_login_target(&map, "local").err().unwrap();
        assert_eq!(err, LoginResolveError::NotRemote("local".into()));
        assert!(err.to_string().contains("stdio"));
    }

    #[test]
    fn a_server_with_configured_auth_is_refused() {
        for (src, how) in [
            (
                "url = \"https://mcp.example.com/mcp\"\nbearer_token_env_var = \"TOKEN\"",
                "bearer_token_env_var",
            ),
            (
                "url = \"https://mcp.example.com/mcp\"\nbearer_token_file = \"token.txt\"",
                "bearer_token_file",
            ),
            (
                "url = \"https://mcp.example.com/mcp\"\n[headers]\nauthorization = \"Bearer x\"",
                "an Authorization header",
            ),
        ] {
            let map = servers(&[("s", src)]);
            assert_eq!(
                resolve_login_target(&map, "s").err(),
                Some(LoginResolveError::ConfiguredAuth {
                    name: "s".into(),
                    how
                }),
                "{src}"
            );
        }
    }
}
