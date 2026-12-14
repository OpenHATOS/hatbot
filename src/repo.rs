//! Bare-repo cache and detached worktrees for PR reviews.
//!
//! All git work shells out to `git`. The installation token is passed only as
//! an `http.extraHeader` on the single process that needs it; it is never
//! written to a git config, a remote URL, or a file.

use std::path::{Path, PathBuf};
use std::process::Command;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;

const REDACTED: &str = "<redacted>";

#[derive(Debug, thiserror::Error)]
pub enum RepoError {
    #[error("git {args:?} failed: {stderr}")]
    Git { args: Vec<String>, stderr: String },
    #[error("io error running git or preparing {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("could not determine the home directory")]
    NoHome,
}

pub type Result<T> = std::result::Result<T, RepoError>;

/// Build the `Authorization: Basic …` header value for a user and token.
pub fn basic_auth_header(user: &str, token: &str) -> String {
    let encoded = STANDARD.encode(format!("{user}:{token}"));
    format!("Authorization: Basic {encoded}")
}

#[derive(Debug, Clone)]
pub struct RepoCache {
    root: PathBuf,
}

impl RepoCache {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// `$HOME/.cache/hatbot/repos`, built from the home directory.
    pub fn default_root() -> Result<PathBuf> {
        let base = directories::BaseDirs::new().ok_or(RepoError::NoHome)?;
        Ok(base.home_dir().join(".cache/hatbot/repos"))
    }

    pub fn bare_path(&self, host: &str, owner: &str, repo: &str) -> PathBuf {
        self.root.join(host).join(owner).join(format!("{repo}.git"))
    }

    /// Fetch `refs/pull/<number>/head` into `refs/hatbot/pr/<number>` of the
    /// cached bare repo, creating the cache on first use.
    pub fn fetch_pr(
        &self,
        host: &str,
        owner: &str,
        repo: &str,
        number: u64,
        remote_url: &str,
        basic_auth: Option<(&str, &str)>,
    ) -> Result<()> {
        let bare = self.bare_path(host, owner, repo);
        if !bare.join("HEAD").exists() {
            if let Some(parent) = bare.parent() {
                std::fs::create_dir_all(parent).map_err(|source| RepoError::Io {
                    path: parent.to_path_buf(),
                    source,
                })?;
            }
            let init = vec![
                "init".to_string(),
                "--bare".into(),
                "-q".into(),
                path_str(&bare),
            ];
            run_git(&init, &[], &[])?;
        }

        let refspec = format!("+refs/pull/{number}/head:refs/hatbot/pr/{number}");
        let mut envs: Vec<(String, String)> = Vec::new();
        let mut secrets: Vec<String> = Vec::new();
        if let Some((user, token)) = basic_auth {
            // Passed via the process environment, not argv, so `ps` cannot see it.
            let header = basic_auth_header(user, token);
            envs.push(("GIT_CONFIG_COUNT".into(), "1".into()));
            envs.push(("GIT_CONFIG_KEY_0".into(), "http.extraHeader".into()));
            envs.push(("GIT_CONFIG_VALUE_0".into(), header.clone()));
            secrets.push(token.to_string());
            if let Some(b64) = header.rsplit(' ').next() {
                secrets.push(b64.to_string());
            }
        }
        let args = vec![
            // No credential helper may see or supply credentials; the header carries them.
            "-c".to_string(),
            "credential.helper=".into(),
            "-C".to_string(),
            path_str(&bare),
            "fetch".into(),
            "--no-tags".into(),
            "--".into(),
            remote_url.to_string(),
            refspec,
        ];
        run_git(&args, &secrets, &envs)
    }

    /// Create a detached worktree at `sha`. Never creates a branch.
    pub fn add_worktree(bare: &Path, sha: &str, dest: &Path) -> Result<()> {
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|source| RepoError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        // Create the checkout directory owner-only first; git accepts an empty existing one.
        create_private_dir(dest)?;
        let args = vec![
            // Repo hooks must not run, and LFS filters must not fetch anything.
            "-c".to_string(),
            "core.hooksPath=/dev/null".into(),
            // A symlink in the PR must not point a stage at files outside the worktree.
            "-c".to_string(),
            "core.symlinks=false".into(),
            "-C".to_string(),
            path_str(bare),
            "worktree".into(),
            "add".into(),
            "--detach".into(),
            "--".into(),
            path_str(dest),
            sha.to_string(),
        ];
        run_git(
            &args,
            &[],
            &[("GIT_LFS_SKIP_SMUDGE".to_string(), "1".to_string())],
        )
    }

    pub fn remove_worktree(bare: &Path, dest: &Path) -> Result<()> {
        let args = vec![
            "-C".to_string(),
            path_str(bare),
            "worktree".into(),
            "remove".into(),
            "--force".into(),
            "--".into(),
            path_str(dest),
        ];
        match run_git(&args, &[], &[]) {
            Err(_) if !dest.exists() => {
                let prune = vec![
                    "-C".to_string(),
                    path_str(bare),
                    "worktree".into(),
                    "prune".into(),
                ];
                run_git(&prune, &[], &[])
            }
            other => other,
        }
    }
}

fn create_private_dir(path: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(path)
        .map_err(|source| RepoError::Io {
            path: path.to_path_buf(),
            source,
        })
}

fn path_str(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

fn redact(text: &str, secrets: &[String]) -> String {
    let mut out = text.to_string();
    for s in secrets.iter().filter(|s| !s.is_empty()) {
        out = out.replace(s.as_str(), REDACTED);
    }
    out
}

fn run_git(args: &[String], secrets: &[String], envs: &[(String, String)]) -> Result<()> {
    let output = Command::new("git")
        .args(args)
        .envs(envs.iter().map(|(k, v)| (k, v)))
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map_err(|source| RepoError::Io {
            path: PathBuf::from("git"),
            source,
        })?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = redact(&String::from_utf8_lossy(&output.stderr), secrets);
    let args = args
        .iter()
        .map(|a| {
            if a.starts_with("http.extraHeader=") {
                "http.extraHeader=<redacted>".to_string()
            } else {
                redact(a, secrets)
            }
        })
        .collect();
    Err(RepoError::Git { args, stderr })
}
