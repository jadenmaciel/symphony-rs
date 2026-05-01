use crate::redaction::redact_secrets;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    env, fs,
    net::{IpAddr, Ipv4Addr},
    path::{Path, PathBuf},
    time::Duration,
};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("workflow file does not exist: {0}")]
    MissingWorkflow(PathBuf),
    #[error("workflow front matter is not valid YAML: {0}")]
    InvalidYaml(#[from] serde_yaml::Error),
    #[error("workflow file could not be read: {0}")]
    Read(#[from] std::io::Error),
    #[error("workspace root escapes workflow directory: {0}")]
    EscapingRoot(PathBuf),
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Workflow {
    pub config: Config,
    pub body: String,
    pub path: PathBuf,
    pub base_dir: PathBuf,
}

impl Workflow {
    pub fn load(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let path = path.as_ref();
        if !path.exists() {
            return Err(ConfigError::MissingWorkflow(path.to_path_buf()));
        }
        let text = fs::read_to_string(path)?;
        let (config, body) = parse_front_matter(&text)?;
        let base_dir = path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let config = config.resolve(&base_dir)?;
        Ok(Self {
            config,
            body,
            path: path.to_path_buf(),
            base_dir,
        })
    }
}

fn parse_front_matter(text: &str) -> Result<(Config, String), ConfigError> {
    if !text.starts_with("---\n") {
        return Ok((Config::default(), text.to_string()));
    }
    let Some(end) = text[4..].find("\n---") else {
        return Ok((Config::default(), text.to_string()));
    };
    let yaml = &text[4..4 + end];
    let rest = text[4 + end + 4..].trim_start_matches('\n').to_string();
    let config = serde_yaml::from_str::<Config>(yaml)?;
    Ok((config, rest))
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    pub tracker: TrackerConfig,
    pub polling: PollingConfig,
    pub workspace: WorkspaceConfig,
    pub hooks: HooksConfig,
    pub agent: AgentConfig,
    pub codex: CodexConfig,
    pub server: HttpConfig,
    pub worker: WorkerConfig,
}

impl Config {
    pub fn resolve(mut self, base_dir: &Path) -> Result<Self, ConfigError> {
        self.tracker.token = self.tracker.token.map(|token| expand_env(&token));
        self.tracker.url = expand_env(&self.tracker.url);
        self.workspace.root = resolve_path(base_dir, &self.workspace.root);
        Ok(self)
    }

    pub fn redacted_json(&self) -> Value {
        redact_secrets(serde_json::to_value(self).unwrap_or(Value::Null))
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct TrackerConfig {
    pub kind: String,
    pub url: String,
    pub token: Option<String>,
    pub project_slug_id: Option<String>,
    pub active_states: Vec<String>,
    pub terminal_states: Vec<String>,
}

impl Default for TrackerConfig {
    fn default() -> Self {
        Self {
            kind: "linear".to_string(),
            url: "https://api.linear.app/graphql".to_string(),
            token: env::var("LINEAR_API_KEY").ok(),
            project_slug_id: None,
            active_states: vec!["in progress".to_string(), "started".to_string()],
            terminal_states: vec!["done".to_string(), "canceled".to_string()],
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct PollingConfig {
    pub interval_seconds: u64,
    pub max_issues: usize,
    pub max_concurrent_agents: usize,
    pub max_concurrent_agents_per_state: usize,
    pub stall_seconds: u64,
    pub retry_initial_seconds: u64,
    pub retry_max_seconds: u64,
}

impl Default for PollingConfig {
    fn default() -> Self {
        Self {
            interval_seconds: 30,
            max_issues: 50,
            max_concurrent_agents: 2,
            max_concurrent_agents_per_state: 1,
            stall_seconds: 900,
            retry_initial_seconds: 30,
            retry_max_seconds: 900,
        }
    }
}

impl PollingConfig {
    pub fn interval(&self) -> Duration {
        Duration::from_secs(self.interval_seconds)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct WorkspaceConfig {
    pub root: PathBuf,
    pub preserve: bool,
}

impl Default for WorkspaceConfig {
    fn default() -> Self {
        Self {
            root: PathBuf::from(".symphony/workspaces"),
            preserve: true,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct HooksConfig {
    pub prepare: Option<String>,
    pub success: Option<String>,
    pub failure: Option<String>,
    pub terminal_cleanup: Option<String>,
    pub timeout_seconds: Option<u64>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct AgentConfig {
    pub prompt: Option<String>,
    pub continuation_prompt: Option<String>,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            prompt: Some("Work the assigned Linear issue to completion.".to_string()),
            continuation_prompt: Some(
                "Continue the issue. Verify and report completion.".to_string(),
            ),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct CodexConfig {
    pub model: Option<String>,
    pub sandbox: String,
    pub approval_policy: String,
    pub dynamic_linear_graphql: bool,
    pub extra: BTreeMap<String, Value>,
}

impl Default for CodexConfig {
    fn default() -> Self {
        Self {
            model: None,
            sandbox: "workspace-write".to_string(),
            approval_policy: "on-failure".to_string(),
            dynamic_linear_graphql: false,
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct HttpConfig {
    pub bind: IpAddr,
    pub port: Option<u16>,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            bind: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: None,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct WorkerConfig {
    pub ssh_hosts: Vec<SshHostConfig>,
    pub max_concurrent_agents_per_host: usize,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SshHostConfig {
    pub name: String,
    pub workspace_root: PathBuf,
}

fn expand_env(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '$' {
            let mut name = String::new();
            while let Some(next) = chars.peek() {
                if next.is_ascii_alphanumeric() || *next == '_' {
                    name.push(*next);
                    chars.next();
                } else {
                    break;
                }
            }
            if name.is_empty() {
                out.push('$');
            } else if let Ok(value) = env::var(&name) {
                out.push_str(&value);
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn resolve_path(base_dir: &Path, path: &Path) -> PathBuf {
    let as_string = path.to_string_lossy();
    if (as_string == "~" || as_string.starts_with("~/"))
        && let Some(home) = env::var_os("HOME")
    {
        return PathBuf::from(home).join(as_string.trim_start_matches("~/"));
    }
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base_dir.join(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn loads_yaml_front_matter() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("WORKFLOW.md");
        let mut file = fs::File::create(&path).unwrap();
        writeln!(
            file,
            "---\npolling:\n  interval_seconds: 7\nworkspace:\n  root: work\n---\n# Body"
        )
        .unwrap();
        let workflow = Workflow::load(&path).unwrap();
        assert_eq!(workflow.config.polling.interval_seconds, 7);
        assert_eq!(workflow.body.trim(), "# Body");
        assert_eq!(workflow.config.workspace.root, dir.path().join("work"));
    }

    #[test]
    fn redacts_config_json() {
        let mut config = Config::default();
        config.tracker.token = Some("secret".to_string());
        let value = config.redacted_json();
        assert_eq!(value["tracker"]["token"], "***REDACTED***");
    }
}
