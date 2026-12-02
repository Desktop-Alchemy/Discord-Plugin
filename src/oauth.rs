use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::{Zeroize, Zeroizing};

const TOKEN_URL: &str = "https://discord.com/api/oauth2/token";
const REVOKE_URL: &str = "https://discord.com/api/oauth2/token/revoke";
const TOKEN_RESPONSE_LIMIT: usize = 64 * 1024;

#[derive(Clone, Serialize, Deserialize)]
pub struct Tokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: Option<u64>,
    #[serde(default)]
    pub revoke_pending: bool,
    #[serde(default)]
    pub notification_read: bool,
}

impl Drop for Tokens {
    fn drop(&mut self) {
        self.access_token.zeroize();
        self.refresh_token.zeroize();
    }
}

impl Tokens {
    pub fn refresh_due(&self, now: u64) -> bool {
        self.refresh_token.is_some()
            && self
                .expires_at
                .is_some_and(|expiry| expiry <= now.saturating_add(60))
    }

    pub async fn refresh(&self, client_id: &str, scopes: &[&str]) -> Result<Self> {
        let refresh = self
            .refresh_token
            .as_deref()
            .context("No Discord refresh token")?;
        let form = refresh_form(client_id, refresh);
        let body = send_form(TOKEN_URL, form).await?;
        parse_tokens(&body, scopes, Some(refresh), unix_now()?)
    }

    pub async fn revoke(&self, client_id: &str) -> Result<()> {
        let (token, hint) = self
            .refresh_token
            .as_deref()
            .map_or((self.access_token.as_str(), "access_token"), |token| {
                (token, "refresh_token")
            });
        let form = form(&[
            ("client_id", client_id),
            ("token", token),
            ("token_type_hint", hint),
        ]);
        send_form(REVOKE_URL, form).await?;
        Ok(())
    }
}

pub fn unix_now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

#[derive(Debug)]
struct OAuthFailure {
    status: reqwest::StatusCode,
    reason: &'static str,
}

impl std::fmt::Display for OAuthFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Discord OAuth rejected the request (HTTP {}, {})",
            self.status, self.reason
        )
    }
}

impl std::error::Error for OAuthFailure {}

pub fn invalid_grant(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<OAuthFailure>()
        .is_some_and(|failure| failure.reason == "invalid_grant")
}

pub struct Pkce {
    verifier: Zeroizing<String>,
    pub challenge: String,
}

impl Pkce {
    pub fn generate() -> Result<Self> {
        let mut entropy = Zeroizing::new([0; 32]);
        getrandom::fill(&mut entropy[..])
            .map_err(|_| anyhow!("could not generate PKCE verifier"))?;
        let verifier = Zeroizing::new(URL_SAFE_NO_PAD.encode(&entropy[..]));
        let challenge = challenge(&verifier);
        Ok(Self {
            verifier,
            challenge,
        })
    }

    pub async fn exchange(
        &self,
        client_id: &str,
        code: &str,
        redirect_uri: Option<&str>,
        required_scopes: &[&str],
    ) -> Result<Tokens> {
        let form = token_form(client_id, code, &self.verifier, redirect_uri);
        let body = send_form(TOKEN_URL, form).await?;
        parse_tokens(&body, required_scopes, None, unix_now()?)
    }
}

async fn send_form(endpoint: &str, form: String) -> Result<Zeroizing<Vec<u8>>> {
    let client = reqwest::Client::builder()
        .tls_backend_native()
        .https_only(true)
        .redirect(Policy::none())
        .timeout(Duration::from_secs(15))
        .build()
        .context("could not initialize the HTTPS client")?;
    let mut response = client
            .post(endpoint)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(form)
            .send()
            .await
            .map_err(|error| {
                let reason = if error.is_timeout() {
                    "timeout"
                } else if error.is_connect() {
                    "connection or TLS handshake failed"
                } else {
                    "request failed"
                };
                let mut source = std::error::Error::source(&error);
                while let Some(cause) = source {
                    if let Some(io_error) = cause.downcast_ref::<std::io::Error>() {
                        return anyhow!(
                            "Discord OAuth token exchange did not receive an HTTP response ({reason}, I/O kind {:?}, OS code {:?})",
                            io_error.kind(), io_error.raw_os_error()
                        );
                    }
                    source = cause.source();
                }
                anyhow!("Discord OAuth token exchange did not receive an HTTP response ({reason})")
            })?;
    let status = response.status();
    let mut body = Zeroizing::new(Vec::new());
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow!("Discord OAuth token reply was interrupted"))?
    {
        if body.len() + chunk.len() > TOKEN_RESPONSE_LIMIT {
            bail!("Discord OAuth token reply exceeds the size limit");
        }
        body.extend_from_slice(&chunk);
    }
    if !status.is_success() {
        let reason = match serde_json::from_slice::<serde_json::Value>(&body)
            .ok()
            .as_ref()
            .and_then(|reply| reply["error"].as_str())
        {
            Some("invalid_request") => "invalid_request",
            Some("invalid_client") => "invalid_client",
            Some("invalid_grant") => "invalid_grant",
            Some("unauthorized_client") => "unauthorized_client",
            Some("invalid_scope") => "invalid_scope",
            _ => "unspecified",
        };
        return Err(OAuthFailure { status, reason }.into());
    }
    Ok(body)
}

fn parse_tokens(
    body: &[u8],
    required_scopes: &[&str],
    previous_refresh: Option<&str>,
    now: u64,
) -> Result<Tokens> {
    #[derive(Deserialize)]
    struct TokenReply {
        access_token: String,
        refresh_token: Option<String>,
        expires_in: u64,
        scope: String,
    }
    let reply: TokenReply = serde_json::from_slice(body)
        .map_err(|_| anyhow!("Discord returned an invalid OAuth token reply"))?;
    let tokens = Tokens {
        access_token: reply.access_token,
        refresh_token: reply
            .refresh_token
            .filter(|token| !token.is_empty())
            .or_else(|| previous_refresh.map(str::to_owned)),
        expires_at: now.checked_add(reply.expires_in),
        revoke_pending: false,
        notification_read: reply
            .scope
            .split_ascii_whitespace()
            .any(|scope| scope == crate::rpc::NOTIFICATION_SCOPE),
    };
    if tokens.access_token.is_empty() || tokens.expires_at.is_none() || reply.expires_in == 0 {
        bail!("Discord returned unusable access token metadata");
    }
    for &scope in required_scopes {
        if !reply.scope.split_ascii_whitespace().any(|s| s == scope) {
            bail!("Discord did not grant the required scope {scope}");
        }
    }
    Ok(tokens)
}

fn form(fields: &[(&str, &str)]) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields.iter().copied())
        .finish()
}

fn refresh_form(client_id: &str, refresh: &str) -> String {
    form(&[
        ("grant_type", "refresh_token"),
        ("client_id", client_id),
        ("refresh_token", refresh),
    ])
}

fn challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn token_form(client_id: &str, code: &str, verifier: &str, redirect_uri: Option<&str>) -> String {
    let mut form = url::form_urlencoded::Serializer::new(String::new());
    form.append_pair("grant_type", "authorization_code")
        .append_pair("client_id", client_id)
        .append_pair("code", code)
        .append_pair("code_verifier", verifier);
    if let Some(uri) = redirect_uri {
        form.append_pair("redirect_uri", uri);
    }
    form.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn s256_uses_url_safe_encoding_without_padding() {
        assert_eq!(
            challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn exchange_uses_a_public_client_and_the_exact_optional_redirect() {
        let uri = "http://127.0.0.1/callback?label=a+b";
        let form = token_form("42", "test-code", "test-verifier", Some(uri));
        let entries: std::collections::HashMap<_, _> =
            url::form_urlencoded::parse(form.as_bytes()).collect();
        assert_eq!(entries["grant_type"], "authorization_code");
        assert_eq!(entries["client_id"], "42");
        assert_eq!(entries["code"], "test-code");
        assert_eq!(entries["code_verifier"], "test-verifier");
        assert_eq!(entries["redirect_uri"], uri);
        assert!(!entries.contains_key("client_secret"));
        assert!(!token_form("42", "test-code", "test-verifier", None).contains("redirect_uri"));
    }

    #[test]
    fn refresh_uses_public_client_credentials_and_tracks_rotated_expiry() {
        let form = refresh_form("42", "original+token");
        let entries: std::collections::HashMap<_, _> =
            url::form_urlencoded::parse(form.as_bytes()).collect();
        assert_eq!(entries["grant_type"], "refresh_token");
        assert_eq!(entries["client_id"], "42");
        assert_eq!(entries["refresh_token"], "original+token");
        assert_eq!(entries.len(), 3);
        let result = parse_tokens(
            br#"{"access_token":"fresh","refresh_token":"rotated","expires_in":3600,"scope":"rpc"}"#,
            &["rpc"], Some("original"), 100,
        ).unwrap();
        assert_eq!(result.refresh_token.as_deref(), Some("rotated"));
        assert!(!result.refresh_due(3639));
        assert!(result.refresh_due(3640));
        let retained = parse_tokens(
            br#"{"access_token":"fresh","expires_in":3600,"scope":"rpc"}"#,
            &["rpc"],
            Some("original"),
            100,
        )
        .unwrap();
        assert_eq!(retained.refresh_token.as_deref(), Some("original"));
    }
}
