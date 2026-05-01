use anyhow::Context;
use async_trait::async_trait;
use clap::{Parser, ValueEnum};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde_json::Value;
use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};
use symphony_codex::{
    CodexDriver, DynamicToolHandler, DynamicToolResult, linear_graphql_tool_spec,
};
use symphony_core::{Scheduler, Workflow, scheduler::ExecutionTarget};
use symphony_http::HttpState;
use symphony_linear::{IssueSource, LINEAR_GRAPHQL_TOOL_NAME, LinearClient, LinearGraphqlInput};
use symphony_ssh::{SshError, SshHostPool};
use tokio::{
    select,
    sync::{Mutex, RwLock, broadcast, mpsc},
    time,
};
use tracing::{error, info, warn};

#[derive(Debug, Parser)]
#[command(
    name = "symphony",
    version,
    about = "Codex orchestration daemon for Linear issues"
)]
struct Args {
    #[arg(default_value = "WORKFLOW.md")]
    workflow: PathBuf,
    #[arg(long)]
    port: Option<u16>,
    #[arg(long)]
    bind: Option<std::net::IpAddr>,
    #[arg(long, value_enum, default_value_t = LogFormat::Text)]
    log_format: LogFormat,
    #[arg(long, hide = true)]
    once: bool,
}

#[derive(Debug, Clone, ValueEnum)]
enum LogFormat {
    Text,
    Json,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    init_tracing(&args.log_format);
    let workflow = Workflow::load(&args.workflow)
        .with_context(|| format!("failed to load workflow {}", args.workflow.display()))?;
    info!(config = %workflow.config.redacted_json(), "loaded workflow");

    let mut config = workflow.config.clone();
    if args.port.is_some() {
        config.server.port = args.port;
    }
    if let Some(bind) = args.bind {
        config.server.bind = bind;
    }

    let linear =
        Arc::new(LinearClient::new(config.tracker.clone()).context("failed to initialize Linear")?);
    let runtime = Arc::new(RwLock::new(build_runtime(config.clone(), linear.clone())));
    let (refresh_tx, mut refresh_rx) = broadcast::channel::<()>(8);
    let mut reload_rx = start_workflow_watcher(args.workflow.clone())?;
    let mut last_valid_workflow = workflow;

    if let Some(port) = config.server.port {
        let addr = SocketAddr::new(config.server.bind, port);
        let http_state = HttpState::new(runtime.read().await.scheduler.clone(), refresh_tx.clone());
        tokio::spawn(async move {
            if let Err(err) = symphony_http::serve(addr, http_state).await {
                error!(error = %err, "http server stopped");
            }
        });
        info!(%addr, "http server started");
    }

    loop {
        let issues = linear
            .as_ref()
            .list_issues()
            .await
            .context("failed to fetch Linear issues")?;
        let (scheduler, driver, interval) = {
            let locked = runtime.read().await;
            (
                locked.scheduler.clone(),
                locked.driver.clone(),
                locked.config.polling.interval(),
            )
        };
        let events = scheduler.reconcile(issues, &driver).await?;
        for event in events {
            info!(?event, "scheduler event");
        }
        if args.once {
            return Ok(());
        }
        select! {
            _ = time::sleep(interval) => {}
            _ = refresh_rx.recv() => {
                info!("manual refresh requested");
            }
            _ = reload_rx.recv() => {
                match Workflow::load(&args.workflow) {
                    Ok(next) => {
                        info!(path=%args.workflow.display(), "workflow reloaded");
                        last_valid_workflow = next.clone();
                        let mut next_config = next.config;
                        if args.port.is_some() {
                            next_config.server.port = args.port;
                        }
                        if let Some(bind) = args.bind {
                            next_config.server.bind = bind;
                        }
                        let mut locked = runtime.write().await;
                        *locked = build_runtime(next_config, linear.clone());
                    }
                    Err(err) => {
                        error!(path=%args.workflow.display(), error=%err, "workflow reload failed; keeping last-known-good");
                        let mut locked = runtime.write().await;
                        *locked = build_runtime(last_valid_workflow.config.clone(), linear.clone());
                    }
                }
            }
        }
    }
}

#[derive(Clone)]
struct RuntimeState {
    scheduler: Scheduler,
    driver: SchedulerDriver,
    config: symphony_core::Config,
}

fn build_runtime(config: symphony_core::Config, linear: Arc<LinearClient>) -> RuntimeState {
    let scheduler = Scheduler::new(config.clone());
    let mut codex = CodexDriver::new(config.codex.clone());
    if config.codex.dynamic_linear_graphql {
        codex = codex.with_dynamic_tool_handler(
            vec![linear_graphql_tool_spec()],
            Arc::new(LinearToolHandler { linear }),
        );
    }
    let ssh_pool = if config.worker.ssh_hosts.is_empty() {
        None
    } else {
        Some(Arc::new(Mutex::new(SshHostPool::new(
            config.worker.ssh_hosts.clone(),
            config.worker.max_concurrent_agents_per_host.max(1),
        ))))
    };
    RuntimeState {
        scheduler,
        driver: SchedulerDriver { codex, ssh_pool },
        config,
    }
}

fn start_workflow_watcher(path: PathBuf) -> anyhow::Result<mpsc::UnboundedReceiver<()>> {
    let (tx, rx) = mpsc::unbounded_channel();
    let (notify_tx, mut notify_rx) = mpsc::unbounded_channel();
    let mut watcher: RecommendedWatcher = notify::recommended_watcher(move |res| {
        let _ = notify_tx.send(res);
    })?;
    watcher.watch(&path, RecursiveMode::NonRecursive)?;
    std::mem::forget(watcher);
    tokio::spawn(async move {
        while let Some(res) = notify_rx.recv().await {
            if let Ok(event) = res
                && matches!(event.kind, EventKind::Create(_) | EventKind::Modify(_))
            {
                time::sleep(Duration::from_millis(250)).await;
                let _ = tx.send(());
            }
        }
    });
    Ok(rx)
}

#[derive(Clone)]
struct SchedulerDriver {
    codex: CodexDriver,
    ssh_pool: Option<Arc<Mutex<SshHostPool>>>,
}

#[async_trait]
impl symphony_core::AgentDriver for SchedulerDriver {
    async fn start_issue(
        &self,
        mut assignment: symphony_core::scheduler::AgentAssignment,
    ) -> anyhow::Result<symphony_core::scheduler::AgentOutcome> {
        let lease = if let Some(pool) = &self.ssh_pool {
            let mut guard = pool.lock().await;
            match guard.acquire() {
                Ok(lease) => Some(lease),
                Err(SshError::NoCapacity) => {
                    return Ok(symphony_core::scheduler::AgentOutcome::HostCapacityExhausted);
                }
                Err(err) => return Err(err.into()),
            }
        } else {
            None
        };
        if let Some(lease) = &lease {
            assignment.target = ExecutionTarget::Ssh {
                host: lease.host.clone(),
                workspace_root: lease.workspace_root.clone(),
            };
        }
        let result = symphony_core::AgentDriver::start_issue(&self.codex, assignment).await;
        if let (Some(pool), Some(lease)) = (&self.ssh_pool, &lease)
            && let Err(err) = pool.lock().await.release(&lease.host)
        {
            warn!(host=%lease.host, error=%err, "failed to release ssh lease");
        }
        result
    }

    async fn interrupt_issue(&self, issue_identifier: &str) -> anyhow::Result<()> {
        symphony_core::AgentDriver::interrupt_issue(&self.codex, issue_identifier).await
    }
}

struct LinearToolHandler {
    linear: Arc<LinearClient>,
}

#[async_trait]
impl DynamicToolHandler for LinearToolHandler {
    async fn handle_tool_call(&self, params: Value) -> anyhow::Result<DynamicToolResult> {
        if params.get("tool").and_then(Value::as_str) != Some(LINEAR_GRAPHQL_TOOL_NAME) {
            return Ok(DynamicToolResult::text("Unsupported dynamic tool."));
        }
        let input: LinearGraphqlInput =
            serde_json::from_value(params.get("arguments").cloned().unwrap_or(Value::Null))?;
        let result = self
            .linear
            .execute_graphql(&input.query, input.variables)
            .await?;
        Ok(DynamicToolResult::text(serde_json::to_string(&result)?))
    }
}

fn init_tracing(format: &LogFormat) {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    match format {
        LogFormat::Text => {
            tracing_subscriber::fmt().with_env_filter(filter).init();
        }
        LogFormat::Json => {
            tracing_subscriber::fmt()
                .json()
                .with_env_filter(filter)
                .init();
        }
    }
}
