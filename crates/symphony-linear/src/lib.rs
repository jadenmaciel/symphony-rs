use async_trait::async_trait;
use chrono::{DateTime, Utc};
use graphql_parser::parse_query;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use symphony_core::{
    config::TrackerConfig,
    issue::{Issue, IssueStateKind, Priority, normalize_label},
};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum LinearError {
    #[error("Linear token is required")]
    MissingToken,
    #[error("GraphQL query must contain exactly one operation")]
    InvalidOperationCount,
    #[error("GraphQL query is invalid: {0}")]
    InvalidGraphql(String),
    #[error("Linear HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("invalid Linear auth header")]
    InvalidAuthHeader,
}

#[async_trait]
pub trait IssueSource: Send + Sync {
    async fn list_issues(&self) -> anyhow::Result<Vec<Issue>>;
    async fn refresh_issues(&self, ids: &[String]) -> anyhow::Result<Vec<Issue>>;
}

#[derive(Clone)]
pub struct LinearClient {
    http: reqwest::Client,
    config: TrackerConfig,
}

impl LinearClient {
    pub fn new(config: TrackerConfig) -> Result<Self, LinearError> {
        if config.api_key.is_none() && config.token.is_none() {
            return Err(LinearError::MissingToken);
        }
        Ok(Self {
            http: reqwest::Client::new(),
            config,
        })
    }

    pub async fn execute_graphql(
        &self,
        query: &str,
        variables: Option<Value>,
    ) -> Result<LinearToolResult, LinearError> {
        validate_single_operation(query)?;
        let response = self
            .http
            .post(&self.config.url)
            .header(CONTENT_TYPE, "application/json")
            .header(AUTHORIZATION, self.auth_header_value()?)
            .json(&json!({
                "query": query,
                "variables": variables.unwrap_or(Value::Object(Default::default())),
            }))
            .send()
            .await?;
        let status_ok = response.status().is_success();
        let raw_body = response.text().await?;
        let response = serde_json::from_str::<Value>(&raw_body).unwrap_or_else(
            |_| json!({"errors":[{"message":"non-json response from Linear"}], "raw": raw_body}),
        );
        let success = status_ok && response.get("errors").is_none();
        Ok(LinearToolResult { success, response })
    }

    fn auth_header_value(&self) -> Result<HeaderValue, LinearError> {
        let token = self
            .config
            .api_key
            .as_deref()
            .or(self.config.token.as_deref())
            .ok_or(LinearError::MissingToken)?;
        HeaderValue::from_str(token).map_err(|_| LinearError::InvalidAuthHeader)
    }

    async fn query_issues(&self, ids: Option<&[String]>) -> Result<Vec<Issue>, LinearError> {
        let query = if ids.is_some() {
            REFRESH_QUERY
        } else {
            LIST_QUERY
        };
        let mut variables = serde_json::Map::new();
        if let Some(project_slug) = self
            .config
            .project_slug
            .as_ref()
            .or(self.config.project_slug_id.as_ref())
        {
            variables.insert("projectSlugId".to_string(), json!(project_slug));
        }
        if let Some(ids) = ids {
            variables.insert("ids".to_string(), json!(ids));
        }
        variables.insert(
            "first".to_string(),
            json!(self.config.active_states.len().max(50)),
        );
        let result = self
            .execute_graphql(query, Some(Value::Object(variables)))
            .await?;
        Ok(parse_issues(&result.response, &self.config))
    }
}

#[async_trait]
impl IssueSource for LinearClient {
    async fn list_issues(&self) -> anyhow::Result<Vec<Issue>> {
        Ok(self.query_issues(None).await?)
    }

    async fn refresh_issues(&self, ids: &[String]) -> anyhow::Result<Vec<Issue>> {
        Ok(self.query_issues(Some(ids)).await?)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LinearToolResult {
    pub success: bool,
    pub response: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LinearGraphqlInput {
    pub query: String,
    #[serde(default)]
    pub variables: Option<Value>,
}

pub fn validate_single_operation(query: &str) -> Result<(), LinearError> {
    let doc =
        parse_query::<&str>(query).map_err(|err| LinearError::InvalidGraphql(err.to_string()))?;
    if doc.definitions.len() == 1 {
        Ok(())
    } else {
        Err(LinearError::InvalidOperationCount)
    }
}

fn parse_issues(value: &Value, config: &TrackerConfig) -> Vec<Issue> {
    let active: BTreeSet<_> = config
        .active_states
        .iter()
        .map(|state| state.to_ascii_lowercase())
        .collect();
    let terminal: BTreeSet<_> = config
        .terminal_states
        .iter()
        .map(|state| state.to_ascii_lowercase())
        .collect();
    value
        .pointer("/data/issues/nodes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|node| parse_issue(node, &active, &terminal))
        .collect()
}

fn parse_issue(
    node: &Value,
    active: &BTreeSet<String>,
    terminal: &BTreeSet<String>,
) -> Option<Issue> {
    let state_name = node.pointer("/state/name")?.as_str()?.to_string();
    let lowered = state_name.to_ascii_lowercase();
    let state_kind = if terminal.contains(&lowered) {
        IssueStateKind::Terminal
    } else if active.contains(&lowered) {
        IssueStateKind::Active
    } else {
        IssueStateKind::Todo
    };
    let labels = node
        .pointer("/labels/nodes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|label| label.get("name").and_then(Value::as_str))
        .map(normalize_label)
        .collect();
    let blocked_by = node
        .pointer("/relations/nodes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|relation| relation.get("type").and_then(Value::as_str) == Some("blocks"))
        .filter_map(|relation| {
            relation
                .pointer("/relatedIssue/identifier")
                .and_then(Value::as_str)
        })
        .map(ToString::to_string)
        .collect();
    Some(Issue {
        id: node.get("id")?.as_str()?.to_string(),
        identifier: node.get("identifier")?.as_str()?.to_string(),
        title: node.get("title")?.as_str()?.to_string(),
        state_name,
        state_kind,
        priority: parse_priority(node.get("priority").and_then(Value::as_i64)),
        created_at: node
            .get("createdAt")
            .and_then(Value::as_str)
            .and_then(|date| DateTime::parse_from_rfc3339(date).ok())
            .map(|date| date.with_timezone(&Utc))?,
        labels,
        blocked_by,
    })
}

fn parse_priority(priority: Option<i64>) -> Priority {
    match priority {
        Some(1) => Priority::Urgent,
        Some(2) => Priority::High,
        Some(3) => Priority::Medium,
        Some(4) => Priority::Low,
        _ => Priority::None,
    }
}

pub const LINEAR_GRAPHQL_TOOL_NAME: &str = "linear_graphql";

pub const LIST_QUERY: &str = r#"
query SymphonyIssues($first: Int!, $projectSlugId: String) {
  issues(first: $first, filter: { project: { slugId: { eq: $projectSlugId } } }) {
    nodes {
      id
      identifier
      title
      priority
      createdAt
      state { name type }
      labels { nodes { name } }
      relations { nodes { type relatedIssue { identifier } } }
    }
  }
}
"#;

pub const REFRESH_QUERY: &str = r#"
query SymphonyRefreshIssues($ids: [ID!], $first: Int!) {
  issues(first: $first, filter: { id: { in: $ids } }) {
    nodes {
      id
      identifier
      title
      priority
      createdAt
      state { name type }
      labels { nodes { name } }
      relations { nodes { type relatedIssue { identifier } } }
    }
  }
}
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[test]
    fn validates_exactly_one_operation() {
        assert!(validate_single_operation("query One { viewer { id } }").is_ok());
        assert!(
            validate_single_operation("query One { viewer { id } } query Two { viewer { id } }")
                .is_err()
        );
    }

    #[test]
    fn parses_issues_with_labels_and_blockers() {
        let config = TrackerConfig::default();
        let value = json!({
            "data": {"issues": {"nodes": [{
                "id": "1",
                "identifier": "AGE-1",
                "title": "Test",
                "priority": 2,
                "createdAt": "2026-01-01T00:00:00Z",
                "state": {"name": "In Progress"},
                "labels": {"nodes": [{"name": " Backend "}]},
                "relations": {"nodes": [{"type": "blocks", "relatedIssue": {"identifier": "AGE-0"}}]}
            }]}}
        });
        let issues = parse_issues(&value, &config);
        assert_eq!(issues[0].priority, Priority::High);
        assert!(issues[0].labels.contains("backend"));
        assert!(issues[0].blocked_by.contains("AGE-0"));
    }

    async fn serve_once(body: Value, status: &str, expected_auth: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let status = status.to_string();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = vec![0u8; 4096];
            let n = stream.read(&mut request).await.unwrap();
            let text = String::from_utf8_lossy(&request[..n]).to_ascii_lowercase();
            assert!(text.contains("authorization:"));
            assert!(text.contains(&expected_auth.to_ascii_lowercase()));
            let body_text = serde_json::to_string(&body).unwrap();
            let response = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
                body_text.len(),
                body_text
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn graphql_errors_pass_through_with_success_false() {
        let cfg = TrackerConfig {
            api_key: Some("lin_api_key".to_string()),
            token: None,
            url: serve_once(
                json!({"errors":[{"message":"bad query"}]}),
                "200 OK",
                "lin_api_key",
            )
            .await,
            ..Default::default()
        };
        let client = LinearClient::new(cfg).unwrap();
        let result = client
            .execute_graphql("query One { viewer { id } }", None)
            .await
            .unwrap();
        assert!(!result.success);
        assert!(result.response["errors"].is_array());
    }

    #[tokio::test]
    async fn non_2xx_keeps_error_payload() {
        let cfg = TrackerConfig {
            api_key: Some("lin_api_key".to_string()),
            token: None,
            url: serve_once(
                json!({"errors":[{"message":"unauthorized"}]}),
                "401 Unauthorized",
                "lin_api_key",
            )
            .await,
            ..Default::default()
        };
        let client = LinearClient::new(cfg).unwrap();
        let result = client
            .execute_graphql("query One { viewer { id } }", None)
            .await
            .unwrap();
        assert!(!result.success);
        assert_eq!(result.response["errors"][0]["message"], "unauthorized");
    }
}
