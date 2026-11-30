//! Streamable HTTP transport: bearer-token check in front of `rmcp`'s service,
//! which does the `Host`/`Origin` (DNS rebinding) checks.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use anyhow::{ensure, Context as _, Result};
use axum::extract::{Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::Router;
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use subtle::ConstantTimeEq;

use super::McpServer;

pub const TOKEN_VAR: &str = "DEVOPSCENTER_MCP_TOKEN";
const MIN_TOKEN_LEN: usize = 32;

/// `ip:port`; a bare `:port` binds loopback.
pub fn parse_addr(raw: &str) -> Result<SocketAddr> {
    let full = if raw.starts_with(':') {
        format!("127.0.0.1{raw}")
    } else {
        raw.to_string()
    };
    full.parse()
        .with_context(|| format!("invalid --http address {raw:?} (use ip:port or :port)"))
}

/// Errors never include the value.
pub fn read_token(value: Option<String>) -> Result<String> {
    let token = value.unwrap_or_default().trim().to_string();
    ensure!(
        token.len() >= MIN_TOKEN_LEN,
        "--http needs {TOKEN_VAR} set to at least {MIN_TOKEN_LEN} characters"
    );
    Ok(token)
}

/// `http`/`https` origins for each allowed host, any port unless one is given.
fn origins(hosts: &[String]) -> Vec<String> {
    hosts
        .iter()
        .flat_map(|host| {
            let authority = if host.parse::<IpAddr>().is_ok_and(|ip| ip.is_ipv6()) {
                format!("[{host}]:*")
            } else if host
                .rsplit_once(':')
                .is_some_and(|(_, p)| p.parse::<u16>().is_ok())
            {
                host.clone()
            } else {
                format!("{host}:*")
            };
            [
                format!("http://{authority}"),
                format!("https://{authority}"),
            ]
        })
        .collect()
}

async fn require_token(State(token): State<Arc<str>>, request: Request, next: Next) -> Response {
    let given = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.as_bytes().strip_prefix(b"Bearer "));
    match given {
        Some(given) if bool::from(given.ct_eq(token.as_bytes())) => next.run(request).await,
        _ => (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
        )
            .into_response(),
    }
}

pub async fn serve_http(
    server: McpServer,
    addr: SocketAddr,
    token: String,
    allowed_hosts: Vec<String>,
) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("binding {addr}"))?;
    let bound = listener.local_addr()?;

    let mut hosts = vec!["localhost".to_string(), "127.0.0.1".into(), "::1".into()];
    hosts.push(bound.ip().to_string());
    hosts.extend(allowed_hosts);
    let config = StreamableHttpServerConfig::default()
        .with_allowed_origins(origins(&hosts))
        .with_allowed_hosts(hosts)
        .with_legacy_session_mode(false)
        .with_json_response(true);
    let service = StreamableHttpService::new(
        move || Ok(server.clone()),
        Arc::new(NeverSessionManager::default()),
        config,
    );
    let app = Router::new()
        .nest_service("/mcp", service)
        .layer(middleware::from_fn_with_state(
            Arc::<str>::from(token),
            require_token,
        ));

    if !bound.ip().is_loopback() {
        eprintln!(
            "warning: {bound} is not loopback and traffic is unencrypted; put a TLS proxy in front"
        );
    }
    eprintln!("listening on http://{bound}/mcp");
    axum::serve(listener, app).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_port_binds_loopback() {
        assert_eq!(
            parse_addr(":8080").unwrap(),
            "127.0.0.1:8080".parse().unwrap()
        );
        assert_eq!(
            parse_addr("0.0.0.0:1").unwrap(),
            "0.0.0.0:1".parse().unwrap()
        );
        assert!(parse_addr("8080").is_err());
    }

    #[test]
    fn token_is_trimmed_then_length_checked() {
        let token = "a".repeat(32);
        assert_eq!(read_token(Some(format!("{token}\n"))).unwrap(), token);
        assert!(read_token(Some("a".repeat(31) + "\n")).is_err());
        assert!(read_token(None).is_err());
    }
}
