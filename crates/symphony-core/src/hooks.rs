use std::{
    path::Path,
    process::Stdio,
    time::{Duration, Instant},
};
use thiserror::Error;
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

#[derive(Debug, Error)]
pub enum HookError {
    #[error("hook timed out after {0:?}")]
    Timeout(Duration),
    #[error("hook failed with status {status}: {stderr}")]
    Failed { status: i32, stderr: String },
    #[error("hook io error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookOutput {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
    pub elapsed: Duration,
}

pub async fn run_hook(
    command: &str,
    cwd: &Path,
    timeout_duration: Duration,
) -> Result<HookOutput, HookError> {
    let started = Instant::now();
    let mut child = Command::new("sh")
        .arg("-lc")
        .arg(command)
        .current_dir(cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let wait = async {
        let status = child.wait().await?;
        let mut out = Vec::new();
        let mut err = Vec::new();
        stdout.read_to_end(&mut out).await?;
        stderr.read_to_end(&mut err).await?;
        Ok::<_, std::io::Error>((status, out, err))
    };

    let (status, stdout, stderr) = timeout(timeout_duration, wait)
        .await
        .map_err(|_| HookError::Timeout(timeout_duration))??;
    let code = status.code().unwrap_or(-1);
    let output = HookOutput {
        status: code,
        stdout: truncate(String::from_utf8_lossy(&stdout).to_string()),
        stderr: truncate(String::from_utf8_lossy(&stderr).to_string()),
        elapsed: started.elapsed(),
    };
    if status.success() {
        Ok(output)
    } else {
        Err(HookError::Failed {
            status: code,
            stderr: output.stderr,
        })
    }
}

fn truncate(mut input: String) -> String {
    const MAX: usize = 16 * 1024;
    if input.len() > MAX {
        input.truncate(MAX);
        input.push_str("\n...[truncated]");
    }
    input
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hook_runs_in_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let output = run_hook("pwd", dir.path(), Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(output.status, 0);
        assert!(output.stdout.contains(dir.path().to_str().unwrap()));
    }
}
