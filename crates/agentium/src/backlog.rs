use std::str::FromStr as _;
use std::sync::Arc;

use anyhow::Context as _;
use backlog_api_core::IntoRequest;
use backlog_core::{
    IssueKey, ProjectIdOrKey, ProjectKey, RepositoryIdOrName, RepositoryName,
    identifier::{IssueId, PullRequestNumber},
};
use backlog_git::{GetPullRequestListParams, GetPullRequestParams};
use backlog_issue::GetIssueParams;
use backlog_user::GetOwnUserParams;
use futures::AsyncReadExt as _;
use http_client::{AsyncBody, HttpClient, RedirectPolicy, Url, http};
use serde::{Deserialize, de::DeserializeOwned};

mod oauth;
pub use oauth::REDIRECT_URI;
pub(crate) use oauth::{Authorization, Credentials};

pub(crate) const CREDENTIALS_URL: &str = "agentium-backlog-oauth";

pub(crate) enum CredentialUpdate {
    Save {
        bytes: Vec<u8>,
        reply: futures::channel::oneshot::Sender<anyhow::Result<()>>,
    },
    LoginRequired,
}

/// `example.backlog.jp` from what `agentium backlog login --space` was given.
pub fn normalize_space_host(input: &str) -> anyhow::Result<String> {
    let trimmed = input.trim();
    let host = trimmed
        .strip_prefix("https://")
        .unwrap_or(trimmed)
        .trim_end_matches('/')
        .to_ascii_lowercase();
    let space = host
        .strip_suffix(".backlog.jp")
        .or_else(|| host.strip_suffix(".backlog.com"))
        .context("expected a Backlog space host such as example.backlog.jp")?;
    anyhow::ensure!(
        (1..=63).contains(&space.len())
            && !space.starts_with('-')
            && !space.ends_with('-')
            && space
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'),
        "expected a Backlog space host such as example.backlog.jp"
    );
    Ok(host)
}

pub enum IssueLookupError {
    /// Backlog has no such issue or project, or the key cannot name one.
    NoSuchIssue(String),
    Other(anyhow::Error),
}

// These read only what Agentium shows, instead of `backlog_git::PullRequest`
// and `backlog_issue::Issue`: those type every field of the response, so a
// field Backlog drops or nulls would fail the whole poll.
#[derive(Debug, Deserialize)]
pub struct BacklogUser {
    pub id: u64,
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct BacklogStatus {
    pub name: String,
}

#[derive(Debug, Deserialize)]
pub struct BacklogIssue {
    pub id: u64,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub status: Option<BacklogStatus>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BacklogPullRequest {
    pub number: u32,
    pub summary: String,
    pub base: String,
    pub branch: String,
    pub status: BacklogStatus,
    #[serde(default)]
    pub created_user: Option<BacklogUser>,
}

struct Session {
    credentials: Credentials,
    unsaved: bool,
    login_required: bool,
}

#[derive(Clone)]
pub struct BacklogClient {
    http: Arc<dyn HttpClient>,
    space_host: Arc<str>,
    session: Arc<smol::lock::Mutex<Session>>,
    updates: smol::channel::Sender<CredentialUpdate>,
}

impl BacklogClient {
    pub(crate) fn new(
        http: Arc<dyn HttpClient>,
        space_host: String,
        credentials: Credentials,
    ) -> (Self, smol::channel::Receiver<CredentialUpdate>) {
        let (updates, receiver) = smol::channel::unbounded();
        let client = Self {
            http,
            space_host: space_host.into(),
            session: Arc::new(smol::lock::Mutex::new(Session {
                credentials,
                unsaved: false,
                login_required: false,
            })),
            updates,
        };
        (client, receiver)
    }

    pub(crate) fn close(&self) {
        self.updates.close();
    }

    pub fn space_host(&self) -> &str {
        &self.space_host
    }

    pub fn issue_url(&self, issue_key: &str) -> String {
        format!("https://{}/view/{issue_key}", self.space_host)
    }

    pub(crate) async fn verify_login(
        http: &dyn HttpClient,
        space_host: &str,
        credentials: &Credentials,
    ) -> anyhow::Result<BacklogUser> {
        let request = GetOwnUserParams::new()
            .to_http_request(&Url::parse(&format!("https://{space_host}"))?)?;
        let response = send_get(http, request, &credentials.access_token).await?;
        anyhow::ensure!(
            response.status().is_success(),
            "Backlog could not verify the signed-in user (HTTP {})",
            response.status()
        );
        read_response(response).await
    }

    pub async fn own_user(&self) -> anyhow::Result<BacklogUser> {
        self.get(&GetOwnUserParams::new()).await
    }

    pub async fn issue(&self, issue_key: &str) -> Result<BacklogIssue, IssueLookupError> {
        let key = IssueKey::from_str(issue_key).map_err(|error| {
            IssueLookupError::NoSuchIssue(format!(
                "{issue_key} is not a Backlog issue key: {error}"
            ))
        })?;
        self.get(&GetIssueParams::new(key)).await.map_err(|error| {
            match error.downcast_ref::<backlog_api_core::Error>() {
                Some(backlog_api_core::Error::HttpStatus { status: 404, .. }) => {
                    IssueLookupError::NoSuchIssue(format!("{error:#}"))
                }
                _ => IssueLookupError::Other(error),
            }
        })
    }

    /// The repository's PRs linked to any of `issue_ids`. Backlog lists PRs
    /// oldest-first, 100 at most, so only an issue with more than 100 linked
    /// PRs could lose its newest ones.
    pub async fn pull_requests_for_issues(
        &self,
        project: &str,
        repo: &str,
        issue_ids: &[u64],
    ) -> anyhow::Result<Vec<BacklogPullRequest>> {
        let issue_ids = issue_ids
            .iter()
            .map(|id| u32::try_from(*id).map(IssueId::new))
            .collect::<Result<Vec<_>, _>>()
            .context("Backlog issue id out of range")?;
        let params = GetPullRequestListParams::new(project_key(project)?, repository(repo)?)
            .issue_ids(issue_ids)
            .count(100);
        self.get(&params).await
    }

    pub async fn pull_request(
        &self,
        project: &str,
        repo: &str,
        number: u32,
    ) -> anyhow::Result<BacklogPullRequest> {
        let params = GetPullRequestParams::new(
            project_key(project)?,
            repository(repo)?,
            PullRequestNumber::new(u64::from(number)),
        );
        self.get(&params).await
    }

    async fn get<T: DeserializeOwned>(&self, params: &impl IntoRequest) -> anyhow::Result<T> {
        let base_url = Url::parse(&format!("https://{}", self.space_host))?;
        let request = params.to_http_request(&base_url)?;
        let token = self.access_token(None).await?;
        let response = send_get(&*self.http, request.clone(), &token).await?;
        if response.status() != http::StatusCode::UNAUTHORIZED {
            return read_response(response).await;
        }
        let token = self.access_token(Some(&token)).await?;
        let response = send_get(&*self.http, request, &token).await?;
        if response.status() == http::StatusCode::UNAUTHORIZED {
            let mut session = self.session.lock().await;
            if session.credentials.access_token == token {
                self.require_login(&mut session)?;
            }
            anyhow::bail!(oauth::LoginRequired);
        }
        read_response(response).await
    }

    fn require_login(&self, session: &mut Session) -> anyhow::Result<()> {
        if !session.login_required {
            session.login_required = true;
            self.updates
                .try_send(CredentialUpdate::LoginRequired)
                .map_err(|_| anyhow::anyhow!("Backlog session ended"))?;
        }
        Ok(())
    }

    async fn access_token(&self, rejected: Option<&str>) -> anyhow::Result<String> {
        // A poll can resolve many issues concurrently. Only refresh the token that failed,
        // and keep the lock through the Keychain write because Backlog rotates refresh tokens.
        let mut session = self.session.lock().await;
        anyhow::ensure!(!self.updates.is_closed(), "Backlog session ended");
        anyhow::ensure!(!session.login_required, oauth::LoginRequired);
        if session.credentials.expires_soon() || rejected == Some(&session.credentials.access_token)
        {
            if let Err(error) = session
                .credentials
                .refresh(&*self.http, self.space_host())
                .await
            {
                if error.is::<oauth::LoginRequired>() {
                    self.require_login(&mut session)?;
                }
                return Err(error);
            }
            session.unsaved = true;
        }
        if session.unsaved {
            let (reply, saved) = futures::channel::oneshot::channel();
            self.updates
                .try_send(CredentialUpdate::Save {
                    bytes: serde_json::to_vec(&session.credentials)?,
                    reply,
                })
                .map_err(|_| anyhow::anyhow!("Backlog session ended"))?;
            saved.await??;
            session.unsaved = false;
        }
        Ok(session.credentials.access_token.clone())
    }
}

async fn send_get(
    http: &dyn HttpClient,
    mut request: http::Request<Vec<u8>>,
    token: &str,
) -> anyhow::Result<http::Response<AsyncBody>> {
    let mut authorization = http::HeaderValue::from_str(&format!("Bearer {token}"))
        .context("invalid Backlog access token")?;
    authorization.set_sensitive(true);
    request
        .headers_mut()
        .insert(http::header::AUTHORIZATION, authorization);
    request.extensions_mut().insert(RedirectPolicy::NoFollow);
    http.send(request.map(AsyncBody::from)).await
}

async fn read_response<T: DeserializeOwned>(
    mut response: http::Response<AsyncBody>,
) -> anyhow::Result<T> {
    let mut body = Vec::new();
    response.body_mut().read_to_end(&mut body).await?;
    Ok(backlog_api_core::parse_response(
        response.status().as_u16(),
        &body,
    )?)
}

// Built as keys and names rather than through `FromStr` on the `IdOrKey`
// types, which would send an all-digit project key or repository name as an id.
fn project_key(project: &str) -> anyhow::Result<ProjectIdOrKey> {
    Ok(ProjectIdOrKey::Key(ProjectKey::from_str(project)?))
}

fn repository(repo: &str) -> anyhow::Result<RepositoryIdOrName> {
    Ok(RepositoryIdOrName::Name(RepositoryName::from_str(repo)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_client::{FakeHttpClient, Response};
    use std::sync::Mutex;

    const HOST: &str = "example.backlog.jp";

    fn credentials(expires_at: i64) -> Credentials {
        let bytes = serde_json::to_vec(&serde_json::json!({
            "client_id": "id", "client_secret": "secret", "access_token": "access",
            "refresh_token": "refresh", "expires_at": expires_at
        }))
        .expect("serialize test credentials");
        Credentials::decode(&bytes).expect("valid credentials")
    }

    fn client_answering(
        status: u16,
        body: &'static str,
    ) -> (
        BacklogClient,
        Arc<Mutex<Vec<http::Request<AsyncBody>>>>,
        smol::channel::Receiver<CredentialUpdate>,
    ) {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let http = FakeHttpClient::create({
            let requests = requests.clone();
            move |request| {
                requests.lock().unwrap().push(request);
                async move {
                    Ok(Response::builder()
                        .status(status)
                        .body(AsyncBody::from(body.as_bytes().to_vec()))?)
                }
            }
        });
        let (client, updates) = BacklogClient::new(http, HOST.into(), credentials(i64::MAX));
        (client, requests, updates)
    }

    #[test]
    fn logout_also_stops_background_clients() {
        let (client, requests, updates) = client_answering(200, r#"{"id":1}"#);
        let background = client.clone();
        client.close();
        assert!(updates.is_closed());
        assert!(smol::block_on(background.own_user()).is_err());
        assert!(requests.lock().expect("lock").is_empty());
    }

    #[test]
    fn pull_requests_are_filtered_by_issue_with_a_bearer_token() {
        let (client, requests, _updates) = client_answering(
            200,
            r#"[{"number":7,"summary":"Fix","base":"main","branch":"PROJ-1/fix",
                 "status":{"id":1,"name":"Open"},"createdUser":{"id":3,"name":"Ann"}}]"#,
        );

        let prs =
            smol::block_on(client.pull_requests_for_issues("PROJ", "app", &[42, 43])).unwrap();

        assert_eq!(prs.len(), 1);
        assert_eq!(prs[0].branch, "PROJ-1/fix");
        assert_eq!(prs[0].created_user.as_ref().map(|user| user.id), Some(3));
        let requests = requests.lock().unwrap();
        let url = Url::parse(&requests[0].uri().to_string()).unwrap();
        assert_eq!(url.host_str(), Some("example.backlog.jp"));
        assert_eq!(
            url.path(),
            "/api/v2/projects/PROJ/git/repositories/app/pullRequests"
        );
        let query: Vec<(String, String)> = url.query_pairs().into_owned().collect();
        assert!(query.contains(&("issueId[]".to_string(), "42".to_string())));
        assert!(query.contains(&("issueId[]".to_string(), "43".to_string())));
        assert!(query.contains(&("count".to_string(), "100".to_string())));
        assert!(query.iter().all(|(name, _)| name != "apiKey"));
        assert!(
            !requests[0]
                .headers()
                .contains_key(backlog_api_core::API_KEY_HEADER)
        );
        let authorization = &requests[0].headers()[http::header::AUTHORIZATION];
        assert_eq!(authorization, "Bearer access");
        assert!(authorization.is_sensitive());
        assert_eq!(
            requests[0].extensions().get::<RedirectPolicy>(),
            Some(&RedirectPolicy::NoFollow)
        );
    }

    const RENEWED: &[u8] = br#"{"access_token":"new","token_type":"Bearer","refresh_token":"rotated","expires_in":3600}"#;

    #[test]
    fn concurrent_expiry_or_unauthorized_refreshes_once_and_persists_rotation() -> anyhow::Result<()>
    {
        use std::sync::atomic::{AtomicUsize, Ordering};
        for (expires_at, initial_gets) in [(0, 0), (i64::MAX, 2)] {
            let old_gets = Arc::new(AtomicUsize::new(0));
            let refreshes = Arc::new(AtomicUsize::new(0));
            let http = FakeHttpClient::create({
                let old_gets = old_gets.clone();
                let refreshes = refreshes.clone();
                move |mut request| {
                    let old_gets = old_gets.clone();
                    let refreshes = refreshes.clone();
                    async move {
                        if request.method() == http::Method::POST {
                            assert_eq!(refreshes.fetch_add(1, Ordering::SeqCst), 0);
                            assert_eq!(
                                request.uri(),
                                "https://example.backlog.jp/api/v2/oauth2/token"
                            );
                            let mut body = String::new();
                            request.body_mut().read_to_string(&mut body).await?;
                            assert_eq!(
                                body,
                                "client_id=id&client_secret=secret&grant_type=refresh_token&refresh_token=refresh"
                            );
                            return Ok(Response::new(AsyncBody::from(RENEWED.to_vec())));
                        }
                        let authorization = &request.headers()[http::header::AUTHORIZATION];
                        if authorization == "Bearer access" {
                            old_gets.fetch_add(1, Ordering::SeqCst);
                            smol::future::yield_now().await;
                            return Ok(Response::builder()
                                .status(401)
                                .body(AsyncBody::default())?);
                        }
                        assert_eq!(authorization, "Bearer new");
                        Ok(Response::new(AsyncBody::from(br#"{"id":7}"#.to_vec())))
                    }
                }
            });
            let (client, updates) = BacklogClient::new(http, HOST.into(), credentials(expires_at));
            let other = client.clone();
            let save = async {
                let CredentialUpdate::Save { bytes, reply } = updates.recv().await? else {
                    anyhow::bail!("expected a Keychain write")
                };
                let restored: serde_json::Value = serde_json::from_slice(&bytes)?;
                assert_eq!(restored["refresh_token"], "rotated");
                assert_eq!(restored["access_token"], "new");
                assert!(reply.send(Ok(())).is_ok());
                anyhow::Ok(())
            };
            smol::block_on(async {
                let (first, second, ()) =
                    futures::try_join!(client.own_user(), other.own_user(), save)?;
                assert_eq!((first.id, second.id), (7, 7));
                anyhow::Ok(())
            })?;
            assert_eq!(old_gets.load(Ordering::SeqCst), initial_gets);
            assert_eq!(refreshes.load(Ordering::SeqCst), 1);
            assert!(updates.is_empty());
        }
        Ok(())
    }

    #[test]
    fn failed_keychain_write_retries_with_the_rotated_credentials() -> anyhow::Result<()> {
        let http = FakeHttpClient::create(|request| async move {
            if request.method() == http::Method::POST {
                Ok(Response::new(AsyncBody::from(RENEWED.to_vec())))
            } else {
                Ok(Response::new(AsyncBody::from(br#"{"id":1}"#.to_vec())))
            }
        });
        let (client, updates) = BacklogClient::new(http, HOST.into(), credentials(0));
        smol::block_on(async {
            let save = async {
                let mut first = None;
                for result in [Err(anyhow::anyhow!("Keychain locked")), Ok(())] {
                    let CredentialUpdate::Save { bytes, reply } = updates.recv().await? else {
                        anyhow::bail!("expected a Keychain write")
                    };
                    if let Some(first) = first.replace(bytes.clone()) {
                        assert_eq!(first, bytes);
                    }
                    assert!(reply.send(result).is_ok());
                }
                anyhow::Ok(())
            };
            let fetch = async {
                assert!(client.own_user().await.is_err());
                assert_eq!(client.own_user().await?.id, 1);
                anyhow::Ok(())
            };
            futures::try_join!(fetch, save)?;
            Ok(())
        })
    }

    #[test]
    fn rejected_refresh_requests_sign_in_once_and_does_not_expose_the_error_body() {
        for status in [400, 401, 500] {
            let http = FakeHttpClient::create(move |request| async move {
                assert_eq!(request.method(), http::Method::POST);
                Ok(Response::builder()
                    .status(status)
                    .body(AsyncBody::from(b"private details".to_vec()))?)
            });
            let (client, updates) = BacklogClient::new(http, HOST.into(), credentials(0));
            for _ in 0..2 {
                let error = smol::block_on(client.own_user()).expect_err("rejected");
                assert!(!format!("{error:#}").contains("private details"));
                assert_eq!(error.is::<oauth::LoginRequired>(), status != 500);
            }
            if status != 500 {
                assert!(matches!(
                    updates.try_recv(),
                    Ok(CredentialUpdate::LoginRequired)
                ));
            }
            assert!(updates.is_empty());
        }
    }

    #[test]
    fn a_second_unauthorized_stops_retrying_but_forbidden_does_not_refresh() -> anyhow::Result<()> {
        let (client, requests, _updates) = client_answering(403, "");
        assert!(smol::block_on(client.own_user()).is_err());
        assert_eq!(requests.lock().expect("lock").len(), 1);

        let http = FakeHttpClient::create(move |request| async move {
            if request.method() == http::Method::POST {
                Ok(Response::new(AsyncBody::from(RENEWED.to_vec())))
            } else {
                Ok(Response::builder().status(401).body(AsyncBody::default())?)
            }
        });
        let (client, updates) = BacklogClient::new(http, HOST.into(), credentials(i64::MAX));
        let save = async {
            let CredentialUpdate::Save { reply, .. } = updates.recv().await? else {
                anyhow::bail!("expected a Keychain write")
            };
            assert!(reply.send(Ok(())).is_ok());
            anyhow::Ok(())
        };
        let (result, saved) = smol::block_on(async { futures::join!(client.own_user(), save) });
        saved?;
        assert!(
            result
                .expect_err("rejected twice")
                .is::<oauth::LoginRequired>()
        );
        assert!(matches!(
            updates.try_recv(),
            Ok(CredentialUpdate::LoginRequired)
        ));
        Ok(())
    }

    #[test]
    fn a_missing_issue_is_told_apart_from_a_failed_lookup() {
        let (client, _, _updates) = client_answering(
            404,
            r#"{"errors":[{"message":"No such issue.","code":6,"moreInfo":""}]}"#,
        );
        assert!(matches!(
            smol::block_on(client.issue("PROJ-9")),
            Err(IssueLookupError::NoSuchIssue(_))
        ));

        let (client, _, _updates) = client_answering(500, "");
        assert!(matches!(
            smol::block_on(client.issue("PROJ-9")),
            Err(IssueLookupError::Other(_))
        ));
    }

    #[test]
    fn a_key_backlog_cannot_have_is_missing_without_asking() {
        let (client, requests, _updates) = client_answering(500, "");
        assert!(matches!(
            smol::block_on(client.issue("proj-1")),
            Err(IssueLookupError::NoSuchIssue(_))
        ));
        assert!(requests.lock().unwrap().is_empty());
    }

    #[test]
    fn space_hosts_are_normalized_and_limited_to_backlog() {
        assert_eq!(
            normalize_space_host(" https://Example.backlog.jp/ ").unwrap(),
            "example.backlog.jp"
        );
        assert_eq!(
            normalize_space_host("example.backlog.com").unwrap(),
            "example.backlog.com"
        );
        assert!(normalize_space_host("example.com").is_err());
        assert!(normalize_space_host("http://example.backlog.jp").is_err());
        assert!(normalize_space_host("example.backlog.jp/view").is_err());
        for bad in [
            "example.net?x.backlog.jp",
            "other.net#.backlog.jp",
            "a@b.backlog.com",
            "foo.backlog.jp:80",
            "x.y.backlog.com",
            ".backlog.jp",
            "foo\\bar.backlog.jp",
        ] {
            assert!(normalize_space_host(bad).is_err());
        }
    }
}
