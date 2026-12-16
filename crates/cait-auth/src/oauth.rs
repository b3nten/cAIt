use crate::OAuthConfig;
use axum::{Router, extract::Query, http::StatusCode, routing::get};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Client, Url, redirect::Policy};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    io,
    net::Ipv4Addr,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{net::TcpListener, sync::mpsc, time::timeout};

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn endpoint(value: &str) -> io::Result<Url> {
    let url = Url::parse(value).map_err(|_| invalid("invalid OAuth endpoint"))?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid(
            "OAuth endpoints must be HTTPS URLs without credentials or fragments",
        ));
    }
    Ok(url)
}

impl OAuthConfig {
    pub fn validate(&self) -> io::Result<()> {
        if self.client_id.trim().is_empty() {
            return Err(invalid("missing OAuth client ID"));
        }
        let url = endpoint(&self.authorization_url)?;
        if url.query_pairs().any(|(key, _)| {
            matches!(
                key.as_ref(),
                "client_id"
                    | "state"
                    | "scope"
                    | "redirect_uri"
                    | "response_type"
                    | "code_challenge"
                    | "code_challenge_method"
            )
        }) {
            return Err(invalid("duplicate OAuth authorization parameters"));
        }
        endpoint(&self.token_url)?;
        Ok(())
    }
}

fn random_string() -> io::Result<String> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes)
        .map_err(|_| io::Error::other("could not generate OAuth randomness"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

#[derive(Deserialize)]
struct Callback {
    state: String,
    code: Option<String>,
    error: Option<String>,
}

async fn receive(listener: TcpListener, state: String) -> io::Result<String> {
    let (send, mut recv) = mpsc::channel(1);
    let app = Router::new().route(
        "/callback",
        get(move |Query(query): Query<Callback>| async move {
            if state != query.state {
                return (StatusCode::BAD_REQUEST, "Invalid authorization state.");
            }
            let result = match (query.code, query.error) {
                (Some(code), None) if !code.is_empty() => Ok(code),
                _ => Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "OAuth authorization denied",
                )),
            };
            let message = if result.is_ok() {
                "Authorization received. You may return to Cait."
            } else {
                "Authorization denied. You may close this window."
            };
            let _ = send.try_send(result);
            (StatusCode::OK, message)
        }),
    );
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let server = axum::serve(listener, app).with_graceful_shutdown(async {
        let _ = stopped.await;
    });
    let server = std::future::IntoFuture::into_future(server);
    tokio::pin!(server);
    tokio::select! {
        result = &mut server => {
            result?;
            Err(io::Error::other("OAuth listener closed"))
        }
        value = recv.recv() => {
            let _ = stop.send(());
            let _ = timeout(Duration::from_secs(1), server).await;
            value.ok_or_else(|| io::Error::other("OAuth callback missing"))?
        }
    }
}

pub async fn authorize(config: &OAuthConfig) -> io::Result<String> {
    config.validate()?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let redirect = format!("http://{}/callback", listener.local_addr()?);
    let state = random_string()?;
    let verifier = random_string()?;
    let mut url = endpoint(&config.authorization_url)?;
    url.query_pairs_mut()
        .append_pair("client_id", &config.client_id)
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", &redirect)
        .append_pair("state", &state)
        .append_pair("code_challenge", &challenge(&verifier))
        .append_pair("code_challenge_method", "S256");
    if !config.scopes.is_empty() {
        url.query_pairs_mut()
            .append_pair("scope", &config.scopes.join(" "));
    }
    let browser = tokio::task::spawn_blocking(move || webbrowser::open(url.as_str()));
    let code = timeout(Duration::from_secs(300), async {
        let callback = receive(listener, state);
        tokio::pin!(callback);
        tokio::select! {
            result = &mut callback => result,
            result = browser => {
                result.map_err(io::Error::other)?
                    .map_err(|_| io::Error::other("could not open the OAuth login page in a browser"))?;
                callback.await
            }
        }
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "OAuth login timed out"))??;
    let tokens = exchange(
        &config.token_url,
        &[
            ("grant_type", "authorization_code"),
            ("client_id", &config.client_id),
            ("redirect_uri", &redirect),
            ("code_verifier", &verifier),
            ("code", &code),
        ],
    )
    .await?;
    Ok(serde_json::to_string(&tokens)?)
}

#[derive(Serialize, Deserialize)]
pub struct Tokens {
    access_token: String,
    refresh_token: Option<String>,
    expires_at: Option<u64>,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
    token_type: Option<String>,
}

fn now() -> io::Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_secs())
}

async fn exchange(url: &str, form: &[(&str, &str)]) -> io::Result<Tokens> {
    let client = Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|_| io::Error::other("could not initialize OAuth client"))?;
    let mut response = client
        .post(url)
        .form(form)
        .send()
        .await
        .map_err(|_| io::Error::other("could not reach OAuth token endpoint"))?;
    if !response.status().is_success() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "OAuth token exchange failed ({})",
                response.status().as_u16()
            ),
        ));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| invalid("invalid OAuth response"))?
    {
        if bytes.len() + chunk.len() > 1024 * 1024 {
            return Err(invalid("oversized OAuth response"));
        }
        bytes.extend_from_slice(&chunk);
    }
    let body: TokenResponse =
        serde_json::from_slice(&bytes).map_err(|_| invalid("invalid OAuth token response"))?;
    if body
        .token_type
        .is_some_and(|kind| !kind.eq_ignore_ascii_case("bearer"))
    {
        return Err(invalid("unsupported OAuth token type"));
    }
    let issued = now()?;
    let tokens = Tokens {
        access_token: body.access_token,
        refresh_token: body.refresh_token,
        expires_at: body
            .expires_in
            .map(|seconds| issued.saturating_add(seconds)),
    };
    tokens.validate()?;
    Ok(tokens)
}

impl Tokens {
    pub fn parse(serialized: &str) -> io::Result<Self> {
        let tokens: Self =
            serde_json::from_str(serialized).map_err(|_| invalid("invalid OAuth token bundle"))?;
        tokens.validate()?;
        Ok(tokens)
    }

    fn validate(&self) -> io::Result<()> {
        if self.access_token.trim().is_empty()
            || self.access_token.chars().any(char::is_control)
            || self
                .refresh_token
                .as_ref()
                .is_some_and(|token| token.trim().is_empty())
        {
            return Err(invalid("invalid OAuth credential"));
        }
        Ok(())
    }

    pub fn access_token(&self) -> &str {
        &self.access_token
    }

    pub async fn refresh_if_needed(&mut self, config: &OAuthConfig) -> io::Result<bool> {
        config.validate()?;
        let Some(expires) = self.expires_at else {
            return Ok(false);
        };
        let now = now()?;
        if expires > now + 60 || (expires > now && self.refresh_token.is_none()) {
            return Ok(false);
        }
        self.refresh(&config.token_url, &config.client_id).await?;
        Ok(true)
    }

    async fn refresh(&mut self, endpoint: &str, client_id: &str) -> io::Result<()> {
        let refresh = self.refresh_token.as_deref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "OAuth access expired; please authorize again",
            )
        })?;
        let mut updated = exchange(
            endpoint,
            &[
                ("grant_type", "refresh_token"),
                ("client_id", client_id),
                ("refresh_token", refresh),
            ],
        )
        .await?;
        if updated.refresh_token.is_none() {
            updated.refresh_token = self.refresh_token.take();
        }
        *self = updated;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::post;

    fn config() -> OAuthConfig {
        OAuthConfig {
            client_id: "desktop".into(),
            authorization_url: "https://example.invalid/authorize".into(),
            token_url: "https://example.invalid/token".into(),
            scopes: vec!["chat".into()],
        }
    }

    #[test]
    fn challenge_matches_rfc_7636() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(
            challenge(verifier),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let first = random_string().unwrap();
        assert_eq!(first.len(), 43);
        assert_ne!(first, random_string().unwrap());
    }

    #[test]
    fn require_secure_endpoints_and_unambiguous_parameters() {
        for url in [
            "http://example.invalid/",
            "https://user:secret@example.invalid/",
            "https://example.invalid/#fragment",
        ] {
            let mut config = config();
            config.token_url = url.into();
            assert!(config.validate().is_err());
        }
        let mut config = config();
        config.authorization_url.push_str("?state=duplicate");
        assert!(config.validate().is_err());
    }

    #[tokio::test]
    async fn callback_ignores_bad_state_then_accepts_encoded_code() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let url = format!("http://{}/callback", listener.local_addr().unwrap());
        let waiter = tokio::spawn(receive(listener, "expected".into()));
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap();
        for query in [
            "state=wrong&code=bad",
            "state=expected&state=wrong&code=bad",
            "code=bad",
        ] {
            let response = client.get(format!("{url}?{query}")).send().await.unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }
        let response = client
            .get(format!("{url}?state=expected&code=a%2Bb"))
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success());
        assert_eq!(waiter.await.unwrap().unwrap(), "a+b");
    }

    #[tokio::test]
    async fn refresh_rotates_access_token_and_retains_or_replaces_refresh_token() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route(
                "/token",
                post(|body: String| async move {
                    assert_eq!(
                        body,
                        "grant_type=refresh_token&client_id=desktop&refresh_token=r%2B1"
                    );
                    r#"{"access_token":"new","expires_in":3600,"token_type":"Bearer"}"#
                }),
            )
            .route(
                "/rotate",
                post(|| async { r#"{"access_token":"newer","refresh_token":"replacement"}"# }),
            )
            .route(
                "/reject",
                post(|| async { (StatusCode::UNAUTHORIZED, "private response") }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut tokens =
            Tokens::parse(r#"{"access_token":"old","refresh_token":"r+1","expires_at":1}"#)
                .unwrap();
        tokens
            .refresh(&format!("{url}/token"), "desktop")
            .await
            .unwrap();
        assert_eq!(tokens.access_token(), "new");
        assert_eq!(tokens.refresh_token.as_deref(), Some("r+1"));
        assert!(!tokens.refresh_if_needed(&config()).await.unwrap());
        tokens
            .refresh(&format!("{url}/rotate"), "desktop")
            .await
            .unwrap();
        assert_eq!(tokens.access_token(), "newer");
        assert_eq!(tokens.refresh_token.as_deref(), Some("replacement"));
        let error = tokens
            .refresh(&format!("{url}/reject"), "desktop")
            .await
            .unwrap_err();
        assert!(!error.to_string().contains("private response"));
        assert_eq!(tokens.access_token(), "newer");
        server.abort();
    }

    #[tokio::test]
    async fn expired_token_without_refresh_requires_reauthorization() {
        let mut tokens = Tokens::parse(r#"{"access_token":"old","expires_at":1}"#).unwrap();
        assert_eq!(
            tokens
                .refresh_if_needed(&config())
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(Tokens::parse(r#"{"access_token":""}"#).is_err());
    }
}
