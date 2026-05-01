use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    Urgent,
    High,
    Medium,
    Low,
    #[default]
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueStateKind {
    Active,
    Todo,
    Terminal,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Issue {
    pub id: String,
    pub identifier: String,
    pub title: String,
    pub state_name: String,
    pub state_kind: IssueStateKind,
    #[serde(default)]
    pub priority: Priority,
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub labels: BTreeSet<String>,
    #[serde(default)]
    pub blocked_by: BTreeSet<String>,
}

impl Issue {
    pub fn is_runnable(&self, known_terminal: &BTreeSet<String>) -> bool {
        self.state_kind == IssueStateKind::Active
            && self
                .blocked_by
                .iter()
                .all(|identifier| known_terminal.contains(identifier))
    }
}

pub fn normalize_label(label: &str) -> String {
    label.trim().to_ascii_lowercase()
}

pub fn sanitize_issue_key(identifier: &str) -> String {
    let mut out = String::with_capacity(identifier.len());
    let mut last_dash = false;
    for ch in identifier.chars() {
        let next = if ch.is_ascii_alphanumeric() {
            Some(ch.to_ascii_lowercase())
        } else if ch == '-' || ch == '_' || ch.is_whitespace() {
            Some('-')
        } else {
            None
        };
        if let Some(ch) = next {
            if ch == '-' {
                if !last_dash && !out.is_empty() {
                    out.push(ch);
                }
                last_dash = true;
            } else {
                out.push(ch);
                last_dash = false;
            }
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "issue".to_string()
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_are_lowercase() {
        assert_eq!(normalize_label(" Bug "), "bug");
    }

    #[test]
    fn issue_keys_are_path_safe() {
        assert_eq!(sanitize_issue_key("../PUR 120!!"), "pur-120");
        assert_eq!(sanitize_issue_key("!!!"), "issue");
    }
}
