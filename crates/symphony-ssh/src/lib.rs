use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf, process::Stdio};
use symphony_core::config::SshHostConfig;
use thiserror::Error;
use tokio::process::Command;

#[derive(Debug, Error)]
pub enum SshError {
    #[error("no SSH host has capacity")]
    NoCapacity,
    #[error("unknown SSH host: {0}")]
    UnknownHost(String),
    #[error("ssh command failed: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostLease {
    pub host: String,
    pub workspace_root: PathBuf,
}

#[derive(Debug, Clone)]
pub struct SshHostPool {
    hosts: BTreeMap<String, SshHostConfig>,
    active: BTreeMap<String, usize>,
    max_per_host: usize,
}

impl SshHostPool {
    pub fn new(hosts: Vec<SshHostConfig>, max_per_host: usize) -> Self {
        Self {
            hosts: hosts
                .into_iter()
                .map(|host| (host.name.clone(), host))
                .collect(),
            active: BTreeMap::new(),
            max_per_host: max_per_host.max(1),
        }
    }

    pub fn acquire(&mut self) -> Result<HostLease, SshError> {
        for (name, host) in &self.hosts {
            let count = *self.active.get(name).unwrap_or(&0);
            if count < self.max_per_host {
                self.active.insert(name.clone(), count + 1);
                return Ok(HostLease {
                    host: name.clone(),
                    workspace_root: host.workspace_root.clone(),
                });
            }
        }
        Err(SshError::NoCapacity)
    }

    pub fn release(&mut self, host: &str) -> Result<(), SshError> {
        let Some(count) = self.active.get_mut(host) else {
            return Err(SshError::UnknownHost(host.to_string()));
        };
        *count = count.saturating_sub(1);
        Ok(())
    }
}

pub async fn run_remote_shell(host: &str, command: &str) -> Result<i32, SshError> {
    let status = Command::new("ssh")
        .arg("-T")
        .arg(host)
        .arg(command)
        .stdin(Stdio::null())
        .status()
        .await?;
    Ok(status.code().unwrap_or(-1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pool_respects_capacity() {
        let mut pool = SshHostPool::new(
            vec![SshHostConfig {
                name: "host-a".to_string(),
                workspace_root: "/tmp/work".into(),
            }],
            1,
        );
        assert_eq!(pool.acquire().unwrap().host, "host-a");
        assert!(matches!(pool.acquire(), Err(SshError::NoCapacity)));
        pool.release("host-a").unwrap();
        assert_eq!(pool.acquire().unwrap().host, "host-a");
    }
}
