use crate::redaction::redact_secrets;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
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
    #[error("required field is missing: {0}")]
    MissingRequiredField(&'static str),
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
        let mut config = config.resolve(&base_dir)?;
        if !body.trim().is_empty() {
            config.agent.prompt = Some(body.clone());
        }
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
        self.tracker.api_key = resolve_secret(
            self.tracker.api_key.as_deref(),
            self.tracker.token.as_deref(),
        );
        self.tracker.token = self.tracker.api_key.clone();
        self.tracker.url = expand_env(&self.tracker.url);
        self.tracker.project_slug = self
            .tracker
            .project_slug
            .or(self.tracker.project_slug_id.clone())
            .map(|slug| expand_env(&slug));
        self.workspace.root = resolve_path(base_dir, &self.workspace.root);
        if self.polling.interval_ms.is_none() {
            self.polling.interval_ms = Some(self.polling.interval_seconds.unwrap_or(30) * 1000);
        }
        Ok(self)
    }

    pub fn redacted_json(&self) -> Value {
        redact_secrets(serde_json::to_value(self).unwrap_or(Value::Null))
    }

    pub fn compatibility_warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        if self.tracker.token.is_some() {
            warnings.push("tracker.token is deprecated; use tracker.api_key".to_string());
        }
        if self.tracker.project_slug_id.is_some() {
            warnings.push(
                "tracker.project_slug_id is deprecated; use tracker.project_slug".to_string(),
            );
        }
        if self.polling.interval_seconds.is_some() {
            warnings.push(
                "polling.interval_seconds is deprecated; use polling.interval_ms".to_string(),
            );
        }
        warnings
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct TrackerConfig {
    pub kind: String,
    pub url: String,
    pub api_key: Option<String>,
    pub token: Option<String>,
    pub project_slug: Option<String>,
    pub project_slug_id: Option<String>,
    pub active_states: Vec<String>,
    pub terminal_states: Vec<String>,
}

impl Default for TrackerConfig {
    fn default() -> Self {
        Self {
            kind: "linear".to_string(),
            url: "https://api.linear.app/graphql".to_string(),
            api_key: env::var("LINEAR_API_KEY").ok(),
            token: env::var("LINEAR_API_KEY").ok(),
            project_slug: None,
            project_slug_id: None,
            active_states: vec!["in progress".to_string(), "started".to_string()],
            terminal_states: vec!["done".to_string(), "canceled".to_string()],
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct PollingConfig {
    pub interval_ms: Option<u64>,
    pub interval_seconds: Option<u64>,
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
            interval_seconds: Some(30),
            interval_ms: None,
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
        Duration::from_millis(self.interval_ms.unwrap_or(30_000))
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
    pub max_concurrent_agents_by_state: BTreeMap<String, usize>,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            prompt: Some("Work the assigned Linear issue to completion.".to_string()),
            continuation_prompt: Some(
                "Continue the issue. Verify and report completion.".to_string(),
            ),
            max_concurrent_agents_by_state: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct CodexConfig {
    pub command: Option<String>,
    pub model: Option<String>,
    pub sandbox: String,
    pub thread_sandbox: Option<String>,
    pub turn_sandbox_policy: Option<String>,
    pub approval_policy: String,
    pub initialize_timeout_ms: Option<u64>,
    pub turn_timeout_ms: Option<u64>,
    pub dynamic_linear_graphql: bool,
    pub extra: BTreeMap<String, Value>,
}

impl Default for CodexConfig {
    fn default() -> Self {
        Self {
            command: None,
            model: None,
            sandbox: "workspace-write".to_string(),
            thread_sandbox: None,
            turn_sandbox_policy: None,
            approval_policy: "on-failure".to_string(),
            initialize_timeout_ms: None,
            turn_timeout_ms: None,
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

fn resolve_secret(preferred: Option<&str>, fallback: Option<&str>) -> Option<String> {
    let raw = preferred.or(fallback)?;
    let expanded = expand_env(raw).trim().to_string();
    if expanded.is_empty() {
        None
    } else {
        Some(expanded)
    }
}

pub fn render_template(
    template: &str,
    values: &BTreeMap<&str, String>,
) -> Result<String, ConfigError> {
    let mut required: BTreeSet<String> = BTreeSet::new();
    let mut i = 0usize;
    let bytes = template.as_bytes();
    while i + 3 < bytes.len() {
        if bytes[i] == b'{' && bytes[i + 1] == b'{' {
            let mut j = i + 2;
            while j + 1 < bytes.len() && !(bytes[j] == b'}' && bytes[j + 1] == b'}') {
                j += 1;
            }
            if j + 1 < bytes.len() {
                let key = template[i + 2..j].trim();
                if !key.is_empty() {
                    required.insert(key.to_string());
                }
                i = j + 2;
                continue;
            }
        }
        i += 1;
    }
    for key in &required {
        if !values.contains_key(key.as_str()) {
            return Err(ConfigError::MissingRequiredField(match key.as_str() {
                "issue" => "issue",
                "attempt" => "attempt",
                _ => "template-variable",
            }));
        }
    }

    let mut out = template.to_string();
    for (key, value) in values {
        out = out.replace(&format!("{{{{{key}}}}}"), value);
        out = out.replace(&format!("{{{{ {key} }}}}"), value);
    }
    Ok(out)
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
        assert_eq!(workflow.config.polling.interval_seconds, Some(7));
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

    #[test]
    fn resolves_empty_env_secret_to_none() {
        let resolved = resolve_secret(Some("$SYMPHONY_DOES_NOT_EXIST"), None);
        assert!(resolved.is_none());
    }
}
