use async_trait::async_trait;
use std::sync::Mutex;
use symphony_core::{
    issue::{Issue, IssueStateKind, Priority},
    scheduler::{AgentAssignment, AgentDriver, AgentOutcome},
};

#[derive(Default)]
pub struct RecordingDriver {
    pub started: Mutex<Vec<String>>,
    pub outcome: Mutex<Option<AgentOutcome>>,
}

#[async_trait]
impl AgentDriver for RecordingDriver {
    async fn start_issue(&self, assignment: AgentAssignment) -> anyhow::Result<AgentOutcome> {
        self.started
            .lock()
            .unwrap()
            .push(assignment.issue.identifier);
        Ok(self
            .outcome
            .lock()
            .unwrap()
            .clone()
            .unwrap_or(AgentOutcome::Completed))
    }

    async fn interrupt_issue(&self, _issue_identifier: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

pub fn issue(identifier: &str) -> Issue {
    Issue {
        id: identifier.to_string(),
        identifier: identifier.to_string(),
        title: "Test issue".to_string(),
        state_name: "In Progress".to_string(),
        state_kind: IssueStateKind::Active,
        priority: Priority::Medium,
        created_at: chrono::Utc::now(),
        labels: Default::default(),
        blocked_by: Default::default(),
    }
}
