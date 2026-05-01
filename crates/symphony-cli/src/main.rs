use anyhow::Context;
use async_trait::async_trait;
use clap::{Parser, ValueEnum};
use serde_json::Value;
use std::{net::SocketAddr, path::PathBuf, sync::Arc};
use symphony_codex::{
    CodexDriver, DynamicToolHandler, DynamicToolResult, linear_graphql_tool_spec,
};
use symphony_core::{Scheduler, Workflow};
use symphony_http::HttpState;
use symphony_linear::{IssueSource, LINEAR_GRAPHQL_TOOL_NAME, LinearClient, LinearGraphqlInput};
use tokio::{select, sync::broadcast, time};
use tracing::{error, info};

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

    let mut config = workflow.config;
    if args.port.is_some() {
        config.server.port = args.port;
    }
    if let Some(bind) = args.bind {
        config.server.bind = bind;
    }

    let scheduler = Scheduler::new(config.clone());
    let linear =
        Arc::new(LinearClient::new(config.tracker.clone()).context("failed to initialize Linear")?);
    let mut driver = CodexDriver::new(config.codex.clone());
    if config.codex.dynamic_linear_graphql {
        driver = driver.with_dynamic_tool_handler(
            vec![linear_graphql_tool_spec()],
            Arc::new(LinearToolHandler {
                linear: linear.clone(),
            }),
        );
    }
    let (refresh_tx, mut refresh_rx) = broadcast::channel::<()>(8);

    if let Some(port) = config.server.port {
        let addr = SocketAddr::new(config.server.bind, port);
        let http_state = HttpState::new(scheduler.clone(), refresh_tx.clone());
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
        let events = scheduler.reconcile(issues, &driver).await?;
        for event in events {
            info!(?event, "scheduler event");
        }
        if args.once {
            return Ok(());
        }
        select! {
            _ = time::sleep(config.polling.interval()) => {}
            _ = refresh_rx.recv() => {
                info!("manual refresh requested");
            }
        }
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
