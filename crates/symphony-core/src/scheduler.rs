use crate::{
    config::{Config, render_template},
    hooks::run_hook,
    issue::{Issue, IssueStateKind},
    workspace::WorkspaceManager,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
};
use tokio::sync::RwLock;
use tracing::warn;

#[async_trait]
pub trait AgentDriver: Send + Sync {
    async fn start_issue(&self, assignment: AgentAssignment) -> anyhow::Result<AgentOutcome>;
    async fn interrupt_issue(&self, issue_identifier: &str) -> anyhow::Result<()>;
}

#[derive(Debug, Clone)]
pub struct AgentAssignment {
    pub issue: Issue,
    pub workspace: PathBuf,
    pub prompt: String,
    pub target: ExecutionTarget,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionTarget {
    Local,
    Ssh {
        host: String,
        workspace_root: PathBuf,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentOutcome {
    Completed,
    Failed(String),
    Interrupted,
    HostCapacityExhausted,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Running,
    Completed,
    Failed,
    Interrupted,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRecord {
    pub issue_identifier: String,
    pub status: RunStatus,
    pub attempts: u32,
    pub started_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub next_retry_at: Option<DateTime<Utc>>,
    pub workspace: PathBuf,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SchedulerSnapshot {
    pub issues: BTreeMap<String, Issue>,
    pub runs: BTreeMap<String, RunRecord>,
    pub terminal: BTreeSet<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SchedulerEvent {
    Dispatched(String),
    SkippedBlocked(String),
    SkippedConcurrency(String),
    InterruptedTerminal(String),
    Completed(String),
    Failed(String),
    SkippedHostCapacity(String),
}

#[derive(Clone)]
pub struct Scheduler {
    config: Config,
    workspace: WorkspaceManager,
    state: Arc<RwLock<SchedulerSnapshot>>,
}

impl Scheduler {
    pub fn new(config: Config) -> Self {
        let workspace = WorkspaceManager::new(config.workspace.root.clone());
        Self {
            config,
            workspace,
            state: Arc::new(RwLock::new(SchedulerSnapshot::default())),
        }
    }

    pub async fn snapshot(&self) -> SchedulerSnapshot {
        self.state.read().await.clone()
    }

    pub async fn reconcile<D: AgentDriver>(
        &self,
        issues: Vec<Issue>,
        driver: &D,
    ) -> anyhow::Result<Vec<SchedulerEvent>> {
        let mut events = Vec::new();
        let now = Utc::now();
        let mut sorted = issues;
        sorted.sort_by(|left, right| {
            left.priority
                .cmp(&right.priority)
                .then(left.created_at.cmp(&right.created_at))
                .then(left.identifier.cmp(&right.identifier))
        });

        let mut to_interrupt = Vec::new();
        {
            let mut state = self.state.write().await;
            state.terminal = sorted
                .iter()
                .filter(|issue| issue.state_kind == IssueStateKind::Terminal)
                .map(|issue| issue.identifier.clone())
                .collect();
            state.issues = sorted
                .iter()
                .map(|issue| (issue.identifier.clone(), issue.clone()))
                .collect();

            let terminal_running: Vec<String> = state
                .runs
                .values()
                .filter(|run| run.status == RunStatus::Running)
                .filter(|run| {
                    state
                        .issues
                        .get(&run.issue_identifier)
                        .is_none_or(|issue| issue.state_kind == IssueStateKind::Terminal)
                })
                .map(|run| run.issue_identifier.clone())
                .collect();

            for identifier in terminal_running {
                if let Some(run) = state.runs.get_mut(&identifier) {
                    run.status = RunStatus::Interrupted;
                    run.updated_at = now;
                    to_interrupt.push(run.issue_identifier.clone());
                }
            }
        }

        for identifier in to_interrupt {
            driver.interrupt_issue(&identifier).await?;
            self.run_post_hook(
                self.config.hooks.terminal_cleanup.as_deref(),
                "terminal_cleanup",
            )
            .await;
            events.push(SchedulerEvent::InterruptedTerminal(identifier));
        }

        for issue in sorted {
            if issue.state_kind != IssueStateKind::Active {
                continue;
            }
            if !self.is_unblocked(&issue).await {
                events.push(SchedulerEvent::SkippedBlocked(issue.identifier.clone()));
                continue;
            }
            if !self.has_capacity(&issue).await {
                events.push(SchedulerEvent::SkippedConcurrency(issue.identifier.clone()));
                continue;
            }
            if !self.retry_ready(&issue, now).await {
                continue;
            }
            let workspace = self.workspace.prepare(&issue)?;
            let attempts = self
                .state
                .read()
                .await
                .runs
                .get(&issue.identifier)
                .map(|run| run.attempts + 1)
                .unwrap_or(1);
            let template = if attempts > 1 {
                self.config.agent.continuation_prompt.as_ref()
            } else {
                self.config.agent.prompt.as_ref()
            }
            .map(String::as_str)
            .unwrap_or("Work the assigned issue {{issue}} attempt {{attempt}}.");
            let mut vars = BTreeMap::new();
            vars.insert("issue", issue.identifier.clone());
            vars.insert("attempt", attempts.to_string());
            let prompt = render_template(template, &vars)?;
            if let Some(command) = &self.config.hooks.prepare
                && let Err(err) = self.run_hook(command, "prepare").await
            {
                {
                    let mut state = self.state.write().await;
                    state.runs.insert(
                        issue.identifier.clone(),
                        RunRecord {
                            issue_identifier: issue.identifier.clone(),
                            status: RunStatus::Failed,
                            attempts,
                            started_at: now,
                            updated_at: now,
                            next_retry_at: Some(
                                now + chrono::Duration::seconds(
                                    self.config.polling.retry_initial_seconds as i64,
                                ),
                            ),
                            workspace: workspace.clone(),
                            last_error: Some(err),
                        },
                    );
                }
                self.run_post_hook(self.config.hooks.failure.as_deref(), "failure")
                    .await;
                events.push(SchedulerEvent::Failed(issue.identifier.clone()));
                continue;
            }
            {
                let mut state = self.state.write().await;
                state.runs.insert(
                    issue.identifier.clone(),
                    RunRecord {
                        issue_identifier: issue.identifier.clone(),
                        status: RunStatus::Running,
                        attempts,
                        started_at: now,
                        updated_at: now,
                        next_retry_at: None,
                        workspace: workspace.clone(),
                        last_error: None,
                    },
                );
            }
            events.push(SchedulerEvent::Dispatched(issue.identifier.clone()));
            let outcome = driver
                .start_issue(AgentAssignment {
                    issue: issue.clone(),
                    workspace,
                    prompt,
                    target: ExecutionTarget::Local,
                })
                .await?;
            if outcome == AgentOutcome::HostCapacityExhausted {
                let mut state = self.state.write().await;
                state.runs.remove(&issue.identifier);
                events.push(SchedulerEvent::SkippedHostCapacity(issue.identifier));
                continue;
            }
            self.record_outcome(&issue.identifier, outcome).await;
            if let Some(run) = self.state.read().await.runs.get(&issue.identifier) {
                match run.status {
                    RunStatus::Completed => {
                        self.run_post_hook(self.config.hooks.success.as_deref(), "success")
                            .await;
                    }
                    RunStatus::Failed => {
                        self.run_post_hook(self.config.hooks.failure.as_deref(), "failure")
                            .await;
                    }
                    RunStatus::Interrupted => {
                        self.run_post_hook(self.config.hooks.failure.as_deref(), "failure")
                            .await;
                    }
                    RunStatus::Running => {}
                }
            }
            match self
                .state
                .read()
                .await
                .runs
                .get(&issue.identifier)
                .map(|run| run.status.clone())
            {
                Some(RunStatus::Completed) => {
                    events.push(SchedulerEvent::Completed(issue.identifier))
                }
                Some(RunStatus::Failed) => events.push(SchedulerEvent::Failed(issue.identifier)),
                _ => {}
            }
        }
        Ok(events)
    }

    async fn is_unblocked(&self, issue: &Issue) -> bool {
        if issue.state_kind != IssueStateKind::Todo {
            return true;
        }
        let state = self.state.read().await;
        issue.is_runnable(&state.terminal)
    }

    async fn has_capacity(&self, issue: &Issue) -> bool {
        let state = self.state.read().await;
        let running: Vec<_> = state
            .runs
            .values()
            .filter(|run| run.status == RunStatus::Running)
            .collect();
        if running.len() >= self.config.polling.max_concurrent_agents {
            return false;
        }
        let same_state = running
            .iter()
            .filter(|run| {
                state
                    .issues
                    .get(&run.issue_identifier)
                    .is_some_and(|running_issue| running_issue.state_name == issue.state_name)
            })
            .count();
        let per_state = self
            .config
            .agent
            .max_concurrent_agents_by_state
            .get(&issue.state_name.to_ascii_lowercase())
            .copied()
            .unwrap_or(self.config.polling.max_concurrent_agents_per_state);
        same_state < per_state
    }

    async fn retry_ready(&self, issue: &Issue, now: DateTime<Utc>) -> bool {
        let state = self.state.read().await;
        match state.runs.get(&issue.identifier) {
            Some(run) if run.status == RunStatus::Running => false,
            Some(run) => run.next_retry_at.is_none_or(|retry| retry <= now),
            None => true,
        }
    }

    async fn record_outcome(&self, identifier: &str, outcome: AgentOutcome) {
        let mut state = self.state.write().await;
        if let Some(run) = state.runs.get_mut(identifier) {
            run.updated_at = Utc::now();
            match outcome {
                AgentOutcome::Completed => {
                    run.status = RunStatus::Completed;
                    run.next_retry_at = Some(run.updated_at);
                }
                AgentOutcome::Interrupted => {
                    run.status = RunStatus::Interrupted;
                    run.next_retry_at = None;
                }
                AgentOutcome::Failed(error) => {
                    run.status = RunStatus::Failed;
                    run.last_error = Some(error);
                    let delay = self
                        .config
                        .polling
                        .retry_initial_seconds
                        .saturating_mul(2_u64.saturating_pow(run.attempts.saturating_sub(1)))
                        .min(self.config.polling.retry_max_seconds);
                    run.next_retry_at =
                        Some(run.updated_at + chrono::Duration::seconds(delay as i64));
                }
                AgentOutcome::HostCapacityExhausted => {}
            }
        }
    }

    async fn run_hook(&self, command: &str, phase: &str) -> Result<(), String> {
        let timeout_seconds = self.config.hooks.timeout_seconds.unwrap_or(30);
        run_hook(
            command,
            &self.config.workspace.root,
            std::time::Duration::from_secs(timeout_seconds),
        )
        .await
        .map(|_| ())
        .map_err(|err| format!("{phase} hook failed: {err}"))
    }

    async fn run_post_hook(&self, command: Option<&str>, phase: &str) {
        if let Some(command) = command
            && let Err(err) = self.run_hook(command, phase).await
        {
            warn!(phase, error = %err, "post-run hook failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::sync::Mutex;

    struct FakeDriver {
        started: Mutex<Vec<String>>,
        host_capacity_exhausted: bool,
    }

    #[async_trait]
    impl AgentDriver for FakeDriver {
        async fn start_issue(&self, assignment: AgentAssignment) -> anyhow::Result<AgentOutcome> {
            self.started
                .lock()
                .unwrap()
                .push(assignment.issue.identifier);
            if self.host_capacity_exhausted {
                Ok(AgentOutcome::HostCapacityExhausted)
            } else {
                Ok(AgentOutcome::Completed)
            }
        }

        async fn interrupt_issue(&self, _issue_identifier: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn issue(identifier: &str, priority: Priority) -> Issue {
        Issue {
            id: identifier.to_string(),
            identifier: identifier.to_string(),
            title: "title".to_string(),
            state_name: "In Progress".to_string(),
            state_kind: IssueStateKind::Active,
            priority,
            created_at: Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap(),
            labels: Default::default(),
            blocked_by: Default::default(),
        }
    }

    use crate::issue::Priority;

    #[tokio::test]
    async fn dispatches_by_priority() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.workspace.root = dir.path().to_path_buf();
        config.polling.max_concurrent_agents = 10;
        config.polling.max_concurrent_agents_per_state = 10;
        let scheduler = Scheduler::new(config);
        let driver = FakeDriver {
            started: Mutex::new(Vec::new()),
            host_capacity_exhausted: false,
        };
        scheduler
            .reconcile(
                vec![
                    issue("LOW-1", Priority::Low),
                    issue("HIGH-1", Priority::High),
                ],
                &driver,
            )
            .await
            .unwrap();
        assert_eq!(
            *driver.started.lock().unwrap(),
            vec!["HIGH-1".to_string(), "LOW-1".to_string()]
        );
    }

    #[tokio::test]
    async fn emits_host_capacity_skip_event() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.workspace.root = dir.path().to_path_buf();
        let scheduler = Scheduler::new(config);
        let driver = FakeDriver {
            started: Mutex::new(Vec::new()),
            host_capacity_exhausted: true,
        };
        let events = scheduler
            .reconcile(vec![issue("HIGH-1", Priority::High)], &driver)
            .await
            .unwrap();
        assert!(events.iter().any(
            |event| matches!(event, SchedulerEvent::SkippedHostCapacity(id) if id == "HIGH-1")
        ));
    }
}
