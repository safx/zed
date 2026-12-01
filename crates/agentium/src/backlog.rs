use std::str::FromStr as _;
use std::sync::Arc;

use anyhow::Context as _;
use backlog_api_core::{API_KEY_HEADER, IntoRequest};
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

/// The Keychain item holding the API key, with the space host as its account.
pub const CREDENTIALS_URL: &str = "agentium-backlog";

#[derive(Clone)]
pub struct BacklogCredentials {
    pub space_host: String,
    pub api_key: String,
}

impl BacklogCredentials {
    pub fn from_keychain_item((space_host, api_key): (String, Vec<u8>)) -> anyhow::Result<Self> {
        Ok(Self {
            space_host,
            api_key: String::from_utf8(api_key)
                .context("the Backlog API key in the Keychain is not UTF-8")?,
        })
    }
}

/// `example.backlog.jp` from what `agentium backlog login --space` was given.
pub fn normalize_space_host(input: &str) -> anyhow::Result<String> {
    let trimmed = input.trim();
    let host = trimmed
        .strip_prefix("https://")
        .unwrap_or(trimmed)
        .trim_end_matches('/')
        .to_ascii_lowercase();
    anyhow::ensure!(
        !host.contains('/') && (host.ends_with(".backlog.jp") || host.ends_with(".backlog.com")),
        "{input:?} is not a Backlog space host such as example.backlog.jp"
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

#[derive(Clone)]
pub struct BacklogClient {
    http: Arc<dyn HttpClient>,
    credentials: BacklogCredentials,
}

impl BacklogClient {
    pub fn new(http: Arc<dyn HttpClient>, credentials: BacklogCredentials) -> Self {
        Self { http, credentials }
    }

    pub fn credentials(&self) -> &BacklogCredentials {
        &self.credentials
    }

    pub fn space_host(&self) -> &str {
        &self.credentials.space_host
    }

    pub fn issue_url(&self, issue_key: &str) -> String {
        format!("https://{}/view/{issue_key}", self.credentials.space_host)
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
        let base_url = Url::parse(&format!("https://{}", self.credentials.space_host))?;
        let (mut parts, body) = params.to_http_request(&base_url)?.into_parts();
        let mut api_key = http::HeaderValue::from_str(&self.credentials.api_key)
            .context("the Backlog API key is not a valid header value")?;
        api_key.set_sensitive(true);
        parts.headers.insert(API_KEY_HEADER, api_key);
        // The key rides in a header, which a redirect to another origin would
        // carry along.
        parts.extensions.insert(RedirectPolicy::NoFollow);
        let mut response = self
            .http
            .send(http::Request::from_parts(parts, AsyncBody::from(body)))
            .await?;
        let mut body = Vec::new();
        response.body_mut().read_to_end(&mut body).await?;
        Ok(backlog_api_core::parse_response(
            response.status().as_u16(),
            &body,
        )?)
    }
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

    fn client_answering(
        status: u16,
        body: &'static str,
    ) -> (BacklogClient, Arc<Mutex<Vec<http::Request<AsyncBody>>>>) {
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
        let client = BacklogClient::new(
            http,
            BacklogCredentials {
                space_host: "example.backlog.jp".to_string(),
                api_key: "secret".to_string(),
            },
        );
        (client, requests)
    }

    #[test]
    fn pull_requests_are_filtered_by_issue_with_the_key_in_a_header() {
        let (client, requests) = client_answering(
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
        assert_eq!(requests[0].headers()[API_KEY_HEADER], "secret");
    }

    #[test]
    fn a_missing_issue_is_told_apart_from_a_failed_lookup() {
        let (client, _) = client_answering(
            404,
            r#"{"errors":[{"message":"No such issue.","code":6,"moreInfo":""}]}"#,
        );
        assert!(matches!(
            smol::block_on(client.issue("PROJ-9")),
            Err(IssueLookupError::NoSuchIssue(_))
        ));

        let (client, _) = client_answering(500, "");
        assert!(matches!(
            smol::block_on(client.issue("PROJ-9")),
            Err(IssueLookupError::Other(_))
        ));
    }

    #[test]
    fn a_key_backlog_cannot_have_is_missing_without_asking() {
        let (client, requests) = client_answering(500, "");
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
    }
}
