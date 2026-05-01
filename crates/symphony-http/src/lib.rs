use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::{Html, IntoResponse},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use std::{net::SocketAddr, sync::Arc};
use symphony_core::scheduler::{Scheduler, SchedulerEvent, SchedulerSnapshot};
use tokio::sync::broadcast;

#[derive(Clone)]
pub struct HttpState {
    scheduler: Scheduler,
    refresh: broadcast::Sender<()>,
}

impl HttpState {
    pub fn new(scheduler: Scheduler, refresh: broadcast::Sender<()>) -> Self {
        Self { scheduler, refresh }
    }
}

pub fn router(state: HttpState) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/api/v1/state", get(state_snapshot))
        .route("/api/v1/refresh", post(refresh))
        .route("/api/v1/{issue_identifier}", get(issue_snapshot))
        .fallback(method_not_allowed)
        .with_state(Arc::new(state))
}

pub async fn serve(addr: SocketAddr, state: HttpState) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, router(state)).await?;
    Ok(())
}

async fn index() -> Html<&'static str> {
    Html("<!doctype html><title>Symphony</title><h1>Symphony</h1>")
}

async fn state_snapshot(State(state): State<Arc<HttpState>>) -> Json<SchedulerSnapshot> {
    Json(state.scheduler.snapshot().await)
}

async fn issue_snapshot(
    State(state): State<Arc<HttpState>>,
    Path(issue_identifier): Path<String>,
) -> impl IntoResponse {
    let snapshot = state.scheduler.snapshot().await;
    if let Some(issue) = snapshot.issues.get(&issue_identifier) {
        Json(IssueResponse {
            issue: issue.clone(),
            run: snapshot.runs.get(&issue_identifier).cloned(),
        })
        .into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse {
                error: "issue not found".to_string(),
            }),
        )
            .into_response()
    }
}

async fn refresh(State(state): State<Arc<HttpState>>) -> Json<RefreshResponse> {
    let accepted = state.refresh.send(()).is_ok();
    Json(RefreshResponse { accepted })
}

async fn method_not_allowed() -> impl IntoResponse {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        Json(ErrorResponse {
            error: "method not allowed".to_string(),
        }),
    )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct IssueResponse {
    issue: symphony_core::Issue,
    run: Option<symphony_core::scheduler::RunRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RefreshResponse {
    accepted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ErrorResponse {
    error: String,
}

#[allow(dead_code)]
fn _event_marker(_: SchedulerEvent) {}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use http::{Request, StatusCode};
    use symphony_core::issue::{Issue, IssueStateKind, Priority};
    use tower::ServiceExt;

    #[tokio::test]
    async fn state_endpoint_returns_json() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = symphony_core::Config::default();
        config.workspace.root = dir.path().to_path_buf();
        let scheduler = Scheduler::new(config);
        let (tx, _) = broadcast::channel(1);
        let app = router(HttpState::new(scheduler, tx));
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/state")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn root_and_method_checks() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = symphony_core::Config::default();
        config.workspace.root = dir.path().to_path_buf();
        let scheduler = Scheduler::new(config);
        let (tx, _) = broadcast::channel(1);
        let app = router(HttpState::new(scheduler, tx));

        let root = app
            .clone()
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(root.status(), StatusCode::OK);

        let not_allowed = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/refresh")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(not_allowed.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    #[tokio::test]
    async fn issue_lookup_hit_and_miss_and_refresh() {
        struct Driver;
        #[async_trait::async_trait]
        impl symphony_core::AgentDriver for Driver {
            async fn start_issue(
                &self,
                _assignment: symphony_core::scheduler::AgentAssignment,
            ) -> anyhow::Result<symphony_core::scheduler::AgentOutcome> {
                Ok(symphony_core::scheduler::AgentOutcome::Completed)
            }
            async fn interrupt_issue(&self, _issue_identifier: &str) -> anyhow::Result<()> {
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let mut config = symphony_core::Config::default();
        config.workspace.root = dir.path().to_path_buf();
        let scheduler = Scheduler::new(config);
        let issue = Issue {
            id: "1".into(),
            identifier: "ISSUE-1".into(),
            title: "t".into(),
            state_name: "In Progress".into(),
            state_kind: IssueStateKind::Active,
            priority: Priority::High,
            created_at: chrono::Utc::now(),
            labels: Default::default(),
            blocked_by: Default::default(),
        };
        scheduler.reconcile(vec![issue], &Driver).await.unwrap();

        let (tx, _) = broadcast::channel(1);
        let app = router(HttpState::new(scheduler, tx));

        let hit = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/ISSUE-1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(hit.status(), StatusCode::OK);

        let miss = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/ISSUE-404")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(miss.status(), StatusCode::NOT_FOUND);

        let refresh = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/refresh")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(refresh.status(), StatusCode::OK);
    }
}
