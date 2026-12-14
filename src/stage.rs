//! Runs one Claude Code stage inside a herdr-core terminal and waits for it.
//!
//! Permission split: `allowed_tools` never lists `Write`. The per-stage settings file
//! grants `Write(<abs path>)` only for each entry in `StageSpec::allowed_writes`, and
//! `--permission-mode dontAsk` denies everything not allowed, so no prompt can block the wait.

use crate::cli::Trust;
use crate::run_dir::RunDir;
pub use crate::store::StageKind;
use std::path::{Path, PathBuf};
use std::process::Command;

// Flag spellings confirmed against `claude --help` and `hc run --help`.
pub const CLAUDE_BIN: &str = "claude";
pub const FLAG_PRINT: &str = "-p";
pub const FLAG_ALLOWED_TOOLS: &str = "--allowed-tools";
pub const FLAG_ADD_DIR: &str = "--add-dir";
pub const FLAG_PERMISSION_MODE: &str = "--permission-mode";
pub const FLAG_SETTINGS: &str = "--settings";
pub const FLAG_MODEL: &str = "--model";
/// Denies anything not allowed, never prompts.
pub const PERMISSION_MODE: &str = "dontAsk";
/// Without `--bg`, `hc run` checks in after this many seconds and leaves the terminal
/// running, so it must outlast any stage.
pub const HC_WAIT_TIMEOUT_SECS: u32 = 7200;
/// Variables removed from the child environment, in addition to every `HATBOT_*` variable.
pub const CLEARED_ENV: &[&str] = &["GH_TOKEN", "GITHUB_TOKEN"];
pub const CLEARED_ENV_PREFIX: &str = "HATBOT_";

#[derive(Debug, thiserror::Error)]
pub enum StageError {
    #[error("hc not found at {0}")]
    HcNotFound(PathBuf),
    #[error("failed to run hc: {0}")]
    Spawn(#[source] std::io::Error),
    #[error("hc exited with {code:?}: {stderr}")]
    HcFailed { code: Option<i32>, stderr: String },
    #[error("claude did not record an exit status; the stage did not complete")]
    Incomplete,
    #[error("claude exited with status {code}")]
    ClaudeFailed { code: i32 },
    #[error("writing settings {path}: {source}")]
    Settings {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

#[derive(Debug, Clone)]
pub struct StageSpec {
    pub kind: StageKind,
    pub cwd: PathBuf,
    pub prompt_file: PathBuf,
    pub output: PathBuf,
    pub model: Option<String>,
    pub trust: Trust,
    pub allowed_writes: Vec<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct StageResult {
    pub terminal: String,
    pub output_exists: bool,
}

pub fn allowed_tools(_kind: StageKind, trust: Trust) -> Vec<&'static str> {
    let mut t = vec!["Read", "Grep", "Glob"];
    if trust == Trust::Trusted {
        t.push("Bash");
    }
    t
}

/// Finder writes `report.md`; reviewer writes `report.md` and `review.json`.
pub fn default_allowed_writes(kind: StageKind, rd: &RunDir) -> Vec<PathBuf> {
    match kind {
        StageKind::Finder => vec![rd.report()],
        StageKind::Reviewer => vec![rd.report(), rd.review()],
    }
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn settings_path(spec: &StageSpec) -> PathBuf {
    run_root(spec).join(format!("{}.settings.json", spec.kind.as_str()))
}

fn write_settings(spec: &StageSpec) -> Result<PathBuf, StageError> {
    let mut allow: Vec<String> = allowed_tools(spec.kind, spec.trust)
        .into_iter()
        .map(String::from)
        .collect();
    // A leading `//` makes the rule an absolute filesystem path.
    allow.extend(
        spec.allowed_writes
            .iter()
            .map(|p| format!("Write(/{})", p.display())),
    );
    allow.extend(
        read_grants(spec)
            .iter()
            .map(|p| format!("Read(/{})", p.display())),
    );
    let json = serde_json::json!({ "permissions": { "allow": allow } });
    let path = settings_path(spec);
    std::fs::write(&path, serde_json::to_vec_pretty(&json).unwrap()).map_err(|source| {
        StageError::Settings {
            path: path.clone(),
            source,
        }
    })?;
    Ok(path)
}

/// The shell script `hc` runs. The prompt file path appears only in the stdin redirect.
fn claude_script(spec: &StageSpec, settings: &Path) -> String {
    let mut parts = vec![CLAUDE_BIN.to_string(), FLAG_PRINT.to_string()];
    if let Some(m) = &spec.model {
        parts.extend([FLAG_MODEL.to_string(), sh_quote(m)]);
    }
    parts.extend([
        FLAG_PERMISSION_MODE.to_string(),
        PERMISSION_MODE.to_string(),
        FLAG_SETTINGS.to_string(),
        sh_quote(&settings.display().to_string()),
        FLAG_ADD_DIR.to_string(),
        sh_quote(&spec.cwd.display().to_string()),
        FLAG_ALLOWED_TOOLS.to_string(),
        sh_quote(&allowed_tools(spec.kind, spec.trust).join(",")),
        "<".to_string(),
        sh_quote(&spec.prompt_file.display().to_string()),
    ]);
    let exit_file = sh_quote(&exit_path(spec).display().to_string());
    // Unset in the script itself so removal does not depend on how the terminal inherits env.
    format!(
        "unset {}; for v in $(env | sed -n 's/^\\({}[A-Za-z0-9_]*\\)=.*/\\1/p'); do unset \"$v\"; done; {}; echo $? > {}",
        CLEARED_ENV.join(" "),
        CLEARED_ENV_PREFIX,
        parts.join(" "),
        exit_file
    )
}

fn run_root(spec: &StageSpec) -> &Path {
    spec.output.parent().unwrap_or_else(|| Path::new("."))
}

fn exit_path(spec: &StageSpec) -> PathBuf {
    run_root(spec).join(format!("{}.exit", spec.kind.as_str()))
}

/// Run-root input files this stage may read: context, diff, its prompt, and for the
/// reviewer the finder's report.
fn read_grants(spec: &StageSpec) -> Vec<PathBuf> {
    let root = run_root(spec);
    let mut r = vec![
        root.join("context.json"),
        root.join("diff.patch"),
        spec.prompt_file.clone(),
    ];
    if spec.kind == StageKind::Reviewer {
        r.push(root.join("report.md"));
    }
    r
}

fn build_command(hc: &Path, spec: &StageSpec, settings: &Path) -> Command {
    let mut cmd = Command::new(hc);
    cmd.arg("run")
        .arg("--cwd")
        .arg(&spec.cwd)
        .arg("--timeout")
        .arg(HC_WAIT_TIMEOUT_SECS.to_string())
        .args(["--", "sh", "-c"])
        .arg(claude_script(spec, settings))
        .current_dir(&spec.cwd);
    for name in CLEARED_ENV {
        cmd.env_remove(name);
    }
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with(CLEARED_ENV_PREFIX) {
            cmd.env_remove(k);
        }
    }
    cmd
}

pub fn run_stage(hc: &Path, spec: &StageSpec) -> Result<StageResult, StageError> {
    if !hc.exists() {
        return Err(StageError::HcNotFound(hc.to_path_buf()));
    }
    let settings = write_settings(spec)?;
    // Stale files from an earlier run must not be mistaken for this run's result.
    for stale in [spec.output.clone(), exit_path(spec)] {
        match std::fs::remove_file(&stale) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(StageError::Settings {
                    path: stale,
                    source,
                });
            }
        }
    }
    let out = build_command(hc, spec, &settings)
        .output()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => StageError::HcNotFound(hc.to_path_buf()),
            _ => StageError::Spawn(e),
        })?;
    if !out.status.success() {
        return Err(StageError::HcFailed {
            code: out.status.code(),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        });
    }
    // hc's own completion semantics are not relied on; only claude's recorded status counts.
    let code = std::fs::read_to_string(exit_path(spec))
        .ok()
        .and_then(|t| t.trim().parse::<i32>().ok())
        .ok_or(StageError::Incomplete)?;
    if code != 0 {
        return Err(StageError::ClaudeFailed { code });
    }
    Ok(StageResult {
        terminal: String::from_utf8_lossy(&out.stdout).trim().to_string(),
        output_exists: spec.output.exists(),
    })
}
