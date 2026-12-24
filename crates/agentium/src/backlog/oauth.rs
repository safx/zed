use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail, ensure};
use futures::AsyncReadExt as _;
use http_client::{AsyncBody, HttpClient, RedirectPolicy, RequestTimeout, Url, http};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const REDIRECT_URI: &str = "http://127.0.0.1:5034/callback";
const LOGIN_TIMEOUT: Duration = Duration::from_secs(180);

pub(crate) struct Authorization {
    server: tiny_http::Server,
    state: String,
    pub url: Url,
}

impl Authorization {
    pub fn start(space_host: &str, client_id: &str) -> Result<Self> {
        let redirect = Url::parse(REDIRECT_URI)?;
        let server = tiny_http::Server::http(redirect.socket_addrs(|| None)?.as_slice()).map_err(
            |error| anyhow::anyhow!("cannot listen for Backlog at {REDIRECT_URI}: {error}"),
        )?;
        let state = Uuid::new_v4().to_string();
        let url = authorization_url(space_host, client_id, &state)?;
        Ok(Self { server, state, url })
    }

    pub fn cancel(&self) {
        self.server.unblock();
    }

    pub async fn code(self: std::sync::Arc<Self>) -> Result<String> {
        smol::unblock(move || self.wait_for_callback()).await
    }

    fn wait_for_callback(&self) -> Result<String> {
        let deadline = Instant::now() + LOGIN_TIMEOUT;
        let host = self.server.server_addr().to_string();
        while let Some(timeout) = deadline.checked_duration_since(Instant::now()) {
            let Some(request) = self.server.recv_timeout(timeout)? else {
                break;
            };
            let result = if request.method() == &tiny_http::Method::Get
                && request
                    .headers()
                    .iter()
                    .any(|header| header.field.equiv("Host") && header.value.as_str() == host)
            {
                callback(request.url(), &self.state)
            } else {
                None
            };
            let (status, message) = match &result {
                Some(Ok(_)) => (
                    200,
                    "Authorization received. Return to the terminal to check your Agentium login.",
                ),
                Some(Err(_)) => (
                    400,
                    "Authorization failed. Return to the terminal and try again.",
                ),
                None => (400, "Invalid Agentium callback."),
            };
            let response = tiny_http::Response::from_string(message)
                .with_status_code(status)
                .with_header(
                    tiny_http::Header::from_bytes("Cache-Control", "no-store")
                        .map_err(|()| anyhow::anyhow!("invalid response header"))?,
                );
            if let Err(error) = request.respond(response) {
                log::warn!("Could not send Backlog sign-in confirmation: {error}");
            }
            if let Some(result) = result {
                return result;
            }
        }
        bail!("Backlog sign-in canceled or timed out. Run 'agentium backlog login' again.")
    }
}

fn authorization_url(space_host: &str, client_id: &str, state: &str) -> Result<Url> {
    let mut url = Url::parse(&format!("https://{space_host}/OAuth2AccessRequest.action"))?;
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", client_id)
        .append_pair("redirect_uri", REDIRECT_URI)
        .append_pair("state", state);
    Ok(url)
}

// Unrelated requests (including an old browser tab) must not consume this login.
fn callback(path: &str, expected_state: &str) -> Option<Result<String>> {
    let (path, query) = path.split_once('?')?;
    if path != "/callback" {
        return None;
    }
    let mut state = None;
    let mut code = None;
    let mut denied = false;
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        match key.as_ref() {
            "state" if state.is_none() => state = Some(value),
            "code" if code.is_none() => code = Some(value),
            "code" | "state" => return None,
            "error" => denied = true,
            _ => {}
        }
    }
    if state.as_deref() != Some(expected_state) {
        return None;
    }
    if denied {
        return Some(Err(anyhow::anyhow!("Backlog authorization was denied")));
    }
    Some(
        code.filter(|code| !code.is_empty())
            .map(|code| code.into_owned())
            .context("Backlog did not return an authorization code"),
    )
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Credentials {
    client_id: String,
    client_secret: String,
    pub access_token: String,
    refresh_token: String,
    expires_at: i64,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    token_type: String,
    expires_in: i64,
    refresh_token: Option<String>,
}

#[derive(Debug)]
pub(super) struct LoginRequired;

impl std::fmt::Display for LoginRequired {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Backlog authorization expired. Run 'agentium backlog login' again.")
    }
}

impl std::error::Error for LoginRequired {}

impl Credentials {
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let credentials: Self = serde_json::from_slice(bytes)
            .map_err(|_| anyhow::anyhow!("invalid Backlog OAuth credentials in Keychain"))?;
        ensure!(
            !credentials.client_id.is_empty()
                && !credentials.client_secret.is_empty()
                && !credentials.access_token.is_empty()
                && !credentials.refresh_token.is_empty(),
            LoginRequired
        );
        Ok(credentials)
    }

    pub async fn exchange(
        http: &dyn HttpClient,
        space_host: &str,
        client_id: String,
        client_secret: String,
        code: String,
    ) -> Result<Self> {
        let tokens = request_tokens(
            http,
            space_host,
            &client_id,
            &client_secret,
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", REDIRECT_URI),
            ],
        )
        .await?;
        let refresh_token = tokens
            .refresh_token
            .context("Backlog did not return a refresh token")?;
        Ok(Self {
            client_id,
            client_secret,
            access_token: tokens.access_token,
            refresh_token,
            expires_at: now().saturating_add(tokens.expires_in),
        })
    }

    pub fn expires_soon(&self) -> bool {
        self.expires_at <= now() + 60
    }

    pub async fn refresh(&mut self, http: &dyn HttpClient, space_host: &str) -> Result<()> {
        let tokens = request_tokens(
            http,
            space_host,
            &self.client_id,
            &self.client_secret,
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", &self.refresh_token),
            ],
        )
        .await?;
        self.access_token = tokens.access_token;
        if let Some(refresh_token) = tokens.refresh_token {
            self.refresh_token = refresh_token;
        }
        self.expires_at = now().saturating_add(tokens.expires_in);
        Ok(())
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

async fn request_tokens(
    http: &dyn HttpClient,
    space_host: &str,
    client_id: &str,
    client_secret: &str,
    grant: &[(&str, &str)],
) -> Result<TokenResponse> {
    let form = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("client_id", client_id)
        .append_pair("client_secret", client_secret)
        .extend_pairs(grant)
        .finish();
    let request = http::Request::post(format!("https://{space_host}/api/v2/oauth2/token"))
        .header(
            http::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .extension(RedirectPolicy::NoFollow)
        .extension(RequestTimeout(Duration::from_secs(15)))
        .body(AsyncBody::from(form.into_bytes()))?;
    let mut response = http
        .send(request)
        .await
        .context("could not reach Backlog for authorization")?;
    let status = response.status();
    // Neither error bodies nor deserialization diagnostics are safe to log here.
    if !status.is_success() {
        if matches!(status.as_u16(), 400 | 401 | 403)
            && grant.contains(&("grant_type", "refresh_token"))
        {
            bail!(LoginRequired);
        }
        bail!("Backlog token request failed (HTTP {status})");
    }
    let mut body = Vec::new();
    response.body_mut().read_to_end(&mut body).await?;
    let tokens: TokenResponse = serde_json::from_slice(&body)
        .map_err(|_| anyhow::anyhow!("invalid Backlog token response"))?;
    ensure!(
        tokens.token_type.eq_ignore_ascii_case("Bearer")
            && !tokens.access_token.is_empty()
            && tokens.expires_in > 0
            && tokens.refresh_token.as_deref() != Some(""),
        "invalid Backlog token response"
    );
    Ok(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_client::{FakeHttpClient, Response};
    use std::collections::BTreeMap;

    #[test]
    fn browser_request_and_code_exchange_use_the_same_redirect() -> Result<()> {
        let host = "example.backlog.jp";
        let url = authorization_url(host, "id+1", "nonce")?;
        assert_eq!(
            url.origin().ascii_serialization(),
            "https://example.backlog.jp"
        );
        assert_eq!(url.path(), "/OAuth2AccessRequest.action");
        let query: BTreeMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(query.len(), 4);
        assert_eq!(query["client_id"], "id+1");
        assert_eq!(query["state"], "nonce");
        assert_eq!(query["redirect_uri"], REDIRECT_URI);
        assert_eq!(query["response_type"], "code");

        let http = FakeHttpClient::create(|mut request| async move {
            if request.method() == http::Method::GET {
                assert_eq!(
                    request.uri(),
                    "https://example.backlog.jp/api/v2/users/myself"
                );
                assert_eq!(
                    request.headers()[http::header::AUTHORIZATION],
                    "Bearer token"
                );
                return Ok(Response::new(AsyncBody::from(
                    br#"{"id":42,"name":"Test"}"#.to_vec(),
                )));
            }
            assert_eq!(request.method(), http::Method::POST);
            assert_eq!(
                request.uri(),
                "https://example.backlog.jp/api/v2/oauth2/token"
            );
            assert_eq!(
                request.extensions().get::<RedirectPolicy>(),
                Some(&RedirectPolicy::NoFollow)
            );
            assert_eq!(
                request.headers()[http::header::CONTENT_TYPE],
                "application/x-www-form-urlencoded"
            );
            let mut body = Vec::new();
            request.body_mut().read_to_end(&mut body).await?;
            let form: BTreeMap<_, _> = url::form_urlencoded::parse(&body).into_owned().collect();
            assert_eq!(form["grant_type"], "authorization_code");
            assert_eq!(form["code"], "a+b=c");
            assert_eq!(form["client_id"], "id+1");
            assert_eq!(form["client_secret"], "s&cr=t");
            assert_eq!(form["redirect_uri"], REDIRECT_URI);
            assert_eq!(form.len(), 5);
            Ok(Response::new(AsyncBody::from(
                br#"{"access_token":"token","token_type":"Bearer","expires_in":3600,"refresh_token":"renew"}"#.to_vec()
            )))
        });
        let credentials = smol::block_on(Credentials::exchange(
            &*http,
            host,
            "id+1".into(),
            "s&cr=t".into(),
            "a+b=c".into(),
        ))?;
        let viewer = smol::block_on(crate::backlog::BacklogClient::verify_login(
            &*http,
            host,
            &credentials,
        ))?;
        assert_eq!(viewer.id, 42);
        let restored = Credentials::decode(&serde_json::to_vec(&credentials)?)?;
        assert!(!restored.expires_soon());
        assert_eq!(restored.refresh_token, "renew");
        assert_eq!(restored.client_secret, "s&cr=t");
        assert!(Credentials::decode(b"old-api-key").is_err());
        Ok(())
    }

    #[test]
    fn only_the_expected_callback_can_complete_or_deny_sign_in() -> Result<()> {
        for path in [
            "/other?state=valid&code=1",
            "/callback?code=1",
            "/callback?state=wrong&code=1",
            "/callback?state=wrong&error=access_denied",
            "/callback?state=valid&state=other&code=1",
            "/callback?state=valid&code=1&code=2",
        ] {
            assert!(callback(path, "valid").is_none());
        }
        for path in [
            "/callback?state=valid&error=access_denied",
            "/callback?state=valid&code=",
        ] {
            assert!(
                callback(path, "valid")
                    .context("expected callback")?
                    .is_err()
            );
        }
        let code = callback("/callback?state=valid&code=a%2Bb%3Dc", "valid")
            .context("expected callback")??;
        assert_eq!(code, "a+b=c");
        Ok(())
    }

    fn loopback() -> Result<std::sync::Arc<Authorization>> {
        let server =
            tiny_http::Server::http("127.0.0.1:0").map_err(|error| anyhow::anyhow!("{error}"))?;
        Ok(std::sync::Arc::new(Authorization {
            server,
            state: "expected".into(),
            url: authorization_url("example.backlog.jp", "id", "expected")?,
        }))
    }

    #[test]
    fn logout_cancels_a_pending_callback() -> Result<()> {
        let auth = loopback()?;
        auth.cancel();
        assert!(smol::block_on(auth.code()).is_err());
        Ok(())
    }

    #[test]
    fn loopback_listener_ignores_an_unrelated_request_then_returns_the_code() -> Result<()> {
        use std::io::{Read as _, Write as _};
        let auth = loopback()?;
        let addr = auth
            .server
            .server_addr()
            .to_ip()
            .context("expected loopback")?;
        let browser = smol::unblock(move || -> Result<()> {
            for (state, status) in [("wrong", "400"), ("expected", "200")] {
                let mut stream = std::net::TcpStream::connect(addr)?;
                stream.set_read_timeout(Some(Duration::from_secs(3)))?;
                write!(
                    stream,
                    "GET /callback?code=sensitive&state={state} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
                )?;
                let mut response = String::new();
                stream.read_to_string(&mut response)?;
                assert!(response.starts_with(&format!("HTTP/1.1 {status}")));
                assert!(!response.contains("sensitive"));
            }
            Ok(())
        });
        let (code, ()) = smol::block_on(futures::future::try_join(auth.code(), browser))?;
        assert_eq!(code, "sensitive");
        Ok(())
    }
}
