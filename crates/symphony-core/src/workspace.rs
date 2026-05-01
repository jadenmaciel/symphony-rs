use crate::issue::{Issue, sanitize_issue_key};
use std::{
    fs,
    path::{Path, PathBuf},
};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum WorkspaceError {
    #[error("workspace path escaped root: {0}")]
    Escaped(PathBuf),
    #[error("workspace io error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone)]
pub struct WorkspaceManager {
    root: PathBuf,
}

impl WorkspaceManager {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn issue_path(&self, issue: &Issue) -> Result<PathBuf, WorkspaceError> {
        let key = sanitize_issue_key(&issue.identifier);
        let path = self.root.join(key);
        ensure_contained(&self.root, &path)?;
        Ok(path)
    }

    pub fn prepare(&self, issue: &Issue) -> Result<PathBuf, WorkspaceError> {
        let path = self.issue_path(issue)?;
        fs::create_dir_all(&path)?;
        Ok(path)
    }
}

pub fn ensure_contained(root: &Path, child: &Path) -> Result<(), WorkspaceError> {
    let root = normalize(root);
    let child = normalize(child);
    if child.starts_with(&root) {
        Ok(())
    } else {
        Err(WorkspaceError::Escaped(child))
    }
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_escaped_paths() {
        let root = Path::new("/tmp/root");
        assert!(ensure_contained(root, Path::new("/tmp/root/child")).is_ok());
        assert!(ensure_contained(root, Path::new("/tmp/root/../other")).is_err());
    }
}
