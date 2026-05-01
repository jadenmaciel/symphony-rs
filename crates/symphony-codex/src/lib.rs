use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::Arc,
    sync::atomic::{AtomicU64, Ordering},
};
use symphony_core::{
    config::CodexConfig,
    scheduler::{AgentAssignment, AgentDriver, AgentOutcome, ExecutionTarget},
};
use thiserror::Error;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::Mutex,
    time::{Duration, timeout},
};

#[derive(Debug, Error)]
pub enum CodexError {
    #[error("codex app-server stdin is unavailable")]
    MissingStdin,
    #[error("codex app-server stdout is unavailable")]
    MissingStdout,
    #[error("json-rpc error from {method}: {message}")]
    Rpc { method: String, message: String },
    #[error("codex app-server connection closed")]
    Closed,
    #[error("codex io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("codex json error: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcMessage {
    pub jsonrpc: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
}

pub struct CodexAppServer {
    child: Child,
    stdin: Mutex<ChildStdin>,
    stdout: Mutex<BufReader<ChildStdout>>,
    pending_events: Mutex<VecDeque<JsonRpcMessage>>,
    next_id: AtomicU64,
}

impl CodexAppServer {
    pub async fn spawn(config: &CodexConfig) -> Result<Self, CodexError> {
        let command = config.command.as_deref().unwrap_or("codex");
        let mut child = Command::new(command)
            .arg("app-server")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .spawn()?;
        let stdin = child.stdin.take().ok_or(CodexError::MissingStdin)?;
        let stdout = child.stdout.take().ok_or(CodexError::MissingStdout)?;
        let server = Self {
            child,
            stdin: Mutex::new(stdin),
            stdout: Mutex::new(BufReader::new(stdout)),
            pending_events: Mutex::new(VecDeque::new()),
            next_id: AtomicU64::new(1),
        };
        server.initialize(config.initialize_timeout_ms).await?;
        Ok(server)
    }

    pub async fn initialize(&self, timeout_ms: Option<u64>) -> Result<(), CodexError> {
        self.request_with_timeout(
            "initialize",
            json!({
                "clientInfo": {"name": "symphony", "version": env!("CARGO_PKG_VERSION")},
                "capabilities": {"experimentalApi": true}
            }),
            timeout_ms,
        )
        .await?;
        self.notify("initialized", json!({})).await?;
        Ok(())
    }

    pub async fn thread_start(
        &self,
        cwd: PathBuf,
        config: &CodexConfig,
        dynamic_tools: Vec<Value>,
    ) -> Result<String, CodexError> {
        let mut params = json!({
            "cwd": cwd,
            "sandbox": config.thread_sandbox.clone().unwrap_or_else(|| config.sandbox.clone()),
            "approvalPolicy": config.approval_policy,
            "dynamicTools": dynamic_tools,
            "experimentalRawEvents": false
        });
        if let Some(model) = &config.model {
            params["model"] = json!(model);
        }
        let response = self.request("thread/start", params).await?;
        Ok(response
            .pointer("/thread/id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string())
    }

    pub async fn turn_start(
        &self,
        thread_id: &str,
        input: &str,
        tool_handler: Option<&dyn DynamicToolHandler>,
        timeout_ms: Option<u64>,
    ) -> Result<(), CodexError> {
        self.request_with_timeout(
            "turn/start",
            json!({
                "threadId": thread_id,
                "input": [{"type": "text", "text": input}]
            }),
            timeout_ms,
        )
        .await?;
        loop {
            let message = self.read_next_message().await?;
            match (message.method.as_deref(), message.id.clone()) {
                (Some("turn/completed"), _) => return Ok(()),
                (Some("item/commandExecution/requestApproval"), Some(id))
                | (Some("item/fileChange/requestApproval"), Some(id))
                | (Some("item/tool/requestUserInput"), Some(id))
                | (Some("item/permissions/requestApproval"), Some(id)) => {
                    self.respond_error(id, "Symphony auto-denied unattended request")
                        .await?;
                }
                (Some("item/tool/call"), Some(id)) => {
                    let params = message.params.unwrap_or(Value::Null);
                    let result = if let Some(handler) = tool_handler {
                        handler
                            .handle_tool_call(params)
                            .await
                            .unwrap_or_else(|err| {
                                DynamicToolResult::text(format!("Tool failed: {err}"))
                            })
                    } else {
                        DynamicToolResult::text("No dynamic tool handler configured.")
                    };
                    self.respond_result(id, result.into_protocol_response())
                        .await?;
                }
                _ => {}
            }
        }
    }

    pub async fn turn_interrupt(&self, thread_id: &str) -> Result<(), CodexError> {
        self.request("turn/interrupt", json!({"threadId": thread_id}))
            .await?;
        Ok(())
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, CodexError> {
        self.request_with_timeout(method, params, None).await
    }

    async fn request_with_timeout(
        &self,
        method: &str,
        params: Value,
        timeout_ms: Option<u64>,
    ) -> Result<Value, CodexError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        self.write_message(&JsonRpcMessage {
            jsonrpc: "2.0".to_string(),
            id: Some(json!(id)),
            method: Some(method.to_string()),
            params: Some(params),
            result: None,
            error: None,
        })
        .await?;
        loop {
            let message = if let Some(ms) = timeout_ms {
                timeout(Duration::from_millis(ms), self.read_next_message())
                    .await
                    .map_err(|_| CodexError::Rpc {
                        method: method.to_string(),
                        message: "request timed out".to_string(),
                    })??
            } else {
                self.read_next_message().await?
            };
            if message.id == Some(json!(id)) {
                if let Some(error) = message.error {
                    return Err(CodexError::Rpc {
                        method: method.to_string(),
                        message: error.message,
                    });
                }
                return Ok(message.result.unwrap_or(Value::Null));
            }
            if let (Some(id), Some(method)) = (message.id.clone(), message.method.as_deref())
                && (method.contains("requestApproval") || method.contains("requestUserInput"))
            {
                self.respond_error(id, "Symphony cannot service request during synchronous RPC")
                    .await?;
                continue;
            }
            if Self::should_queue_during_request(&message) {
                let mut pending = self.pending_events.lock().await;
                pending.push_back(message);
            }
        }
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), CodexError> {
        self.write_message(&JsonRpcMessage {
            jsonrpc: "2.0".to_string(),
            id: None,
            method: Some(method.to_string()),
            params: Some(params),
            result: None,
            error: None,
        })
        .await
    }

    async fn respond_result(&self, id: Value, result: Value) -> Result<(), CodexError> {
        self.write_message(&JsonRpcMessage {
            jsonrpc: "2.0".to_string(),
            id: Some(id),
            method: None,
            params: None,
            result: Some(result),
            error: None,
        })
        .await
    }

    async fn respond_error(&self, id: Value, message: &str) -> Result<(), CodexError> {
        self.write_message(&JsonRpcMessage {
            jsonrpc: "2.0".to_string(),
            id: Some(id),
            method: None,
            params: None,
            result: None,
            error: Some(JsonRpcError {
                code: 1,
                message: message.to_string(),
            }),
        })
        .await
    }

    async fn write_message(&self, message: &JsonRpcMessage) -> Result<(), CodexError> {
        let mut stdin = self.stdin.lock().await;
        let line = serde_json::to_vec(message)?;
        stdin.write_all(&line).await?;
        stdin.write_all(b"\n").await?;
        stdin.flush().await?;
        Ok(())
    }

    async fn read_message(&self) -> Result<JsonRpcMessage, CodexError> {
        let mut stdout = self.stdout.lock().await;
        let mut line = String::new();
        if stdout.read_line(&mut line).await? == 0 {
            return Err(CodexError::Closed);
        }
        Ok(serde_json::from_str(&line)?)
    }

    async fn read_next_message(&self) -> Result<JsonRpcMessage, CodexError> {
        if let Some(message) = self.pending_events.lock().await.pop_front() {
            return Ok(message);
        }
        self.read_message().await
    }

    fn should_queue_during_request(message: &JsonRpcMessage) -> bool {
        matches!(
            message.method.as_deref(),
            Some("item/tool/call")
                | Some("turn/completed")
                | Some("turn/started")
                | Some("turn/errored")
                | Some("item/started")
                | Some("item/completed")
        )
    }
}

impl Drop for CodexAppServer {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

#[async_trait]
pub trait DynamicToolHandler: Send + Sync {
    async fn handle_tool_call(&self, params: Value) -> anyhow::Result<DynamicToolResult>;
}

#[derive(Debug, Clone)]
pub struct DynamicToolResult {
    pub text: String,
}

impl DynamicToolResult {
    pub fn text(text: impl Into<String>) -> Self {
        Self { text: text.into() }
    }

    fn into_protocol_response(self) -> Value {
        json!({
            "content": [{"type": "input_text", "text": self.text}]
        })
    }
}

#[derive(Clone)]
pub struct CodexDriver {
    pub config: CodexConfig,
    pub dynamic_tools: Vec<Value>,
    pub tool_handler: Option<Arc<dyn DynamicToolHandler>>,
}

impl CodexDriver {
    pub fn new(config: CodexConfig) -> Self {
        Self {
            config,
            dynamic_tools: Vec::new(),
            tool_handler: None,
        }
    }

    pub fn with_dynamic_tool_handler(
        mut self,
        specs: Vec<Value>,
        handler: Arc<dyn DynamicToolHandler>,
    ) -> Self {
        self.dynamic_tools = specs;
        self.tool_handler = Some(handler);
        self
    }
}

#[async_trait]
impl AgentDriver for CodexDriver {
    async fn start_issue(&self, assignment: AgentAssignment) -> anyhow::Result<AgentOutcome> {
        let server = spawn_server_for_assignment(&self.config, &assignment).await?;
        let thread = server
            .thread_start(
                assignment.workspace,
                &self.config,
                self.dynamic_tools.clone(),
            )
            .await?;
        let input = format!(
            "{}\n\nIssue: {} - {}\n",
            assignment.prompt, assignment.issue.identifier, assignment.issue.title
        );
        match server
            .turn_start(
                &thread,
                &input,
                self.tool_handler.as_deref(),
                self.config.turn_timeout_ms,
            )
            .await
        {
            Ok(()) => Ok(AgentOutcome::Completed),
            Err(error) => Ok(AgentOutcome::Failed(error.to_string())),
        }
    }

    async fn interrupt_issue(&self, _issue_identifier: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

async fn spawn_server_for_assignment(
    config: &CodexConfig,
    assignment: &AgentAssignment,
) -> Result<CodexAppServer, CodexError> {
    let command = config.command.as_deref().unwrap_or("codex");
    let mut cmd = match &assignment.target {
        ExecutionTarget::Local => {
            let mut c = Command::new(command);
            c.current_dir(&assignment.workspace)
                .arg("app-server")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::inherit());
            c
        }
        ExecutionTarget::Ssh {
            host,
            workspace_root,
        } => {
            let remote_cwd = workspace_root.join(&assignment.issue.identifier);
            let remote_cmd = format!("cd {} && {} app-server", remote_cwd.display(), command);
            let mut c = Command::new("ssh");
            c.arg("-T")
                .arg(host)
                .arg(remote_cmd)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::inherit());
            c
        }
    };
    let mut child = cmd.spawn()?;
    let stdin = child.stdin.take().ok_or(CodexError::MissingStdin)?;
    let stdout = child.stdout.take().ok_or(CodexError::MissingStdout)?;
    let server = CodexAppServer {
        child,
        stdin: Mutex::new(stdin),
        stdout: Mutex::new(BufReader::new(stdout)),
        pending_events: Mutex::new(VecDeque::new()),
        next_id: AtomicU64::new(1),
    };
    server.initialize(config.initialize_timeout_ms).await?;
    Ok(server)
}

pub fn linear_graphql_tool_spec() -> Value {
    json!({
        "name": "linear_graphql",
        "description": "Execute one validated Linear GraphQL operation for the current Symphony issue.",
        "inputSchema": {
            "type": "object",
            "required": ["query"],
            "properties": {
                "query": {"type": "string"},
                "variables": {"type": "object"}
            },
            "additionalProperties": false
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializes_jsonrpc_request() {
        let message = JsonRpcMessage {
            jsonrpc: "2.0".to_string(),
            id: Some(json!(1)),
            method: Some("initialize".to_string()),
            params: Some(json!({})),
            result: None,
            error: None,
        };
        let line = serde_json::to_string(&message).unwrap();
        assert!(line.contains("\"method\":\"initialize\""));
    }

    #[test]
    fn tool_spec_has_expected_name() {
        assert_eq!(linear_graphql_tool_spec()["name"], "linear_graphql");
    }
}
