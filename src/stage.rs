//! Runs one Claude Code stage inside a herdr-core terminal and waits for it.
//!
//! Permission split: `allowed_tools` never lists `Write`. The per-stage settings file
//! grants `Edit(<abs path>)`, which covers the Write tool, only for each entry in `StageSpec::allowed_writes`, and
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
/// Built-in tools made available at all; anything not listed is removed, not just denied.
pub const FLAG_TOOLS: &str = "--tools";
/// An empty value loads no user, project or local settings, so a checkout's
/// `.claude/settings.json` and the user's own settings cannot add hooks or permissions.
/// The `--settings` file below still applies.
pub const FLAG_SETTING_SOURCES: &str = "--setting-sources";
/// Given with no `--mcp-config`, so no MCP server loads from anywhere.
pub const FLAG_STRICT_MCP: &str = "--strict-mcp-config";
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
    /// Absolute path patterns the stage may never read (key files, credential directories).
    /// A trailing `/**` covers a directory.
    pub deny_read: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct StageResult {
    pub terminal: String,
    pub output_exists: bool,
}

/// Built-in tools the stage gets, apart from `Write` (which is path-restricted in the
/// settings file). Only the finder under `trusted` gets `Bash`; nobody gets web tools.
pub fn allowed_tools(kind: StageKind, trust: Trust) -> Vec<&'static str> {
    let mut t = vec!["Read", "Grep", "Glob"];
    if kind == StageKind::Finder && trust == Trust::Trusted {
        t.push("Bash");
    }
    t
}

/// Permission rules for reading. Claude Code applies only `Read(path)` rules to file reads,
/// and they cover Grep and Glob too; `Grep(...)` and `Glob(...)` rules are ignored. Bare `Read`
/// is never granted: reads are scoped to the worktree. The exact run-root input files are
/// granted in the settings file only, so their paths stay out of argv.
pub fn read_rules(spec: &StageSpec) -> Vec<String> {
    // A leading `//` makes the rule an absolute filesystem path.
    vec![format!("Read(/{}/**)", spec.cwd.display())]
}

/// Rules passed to `--allowed-tools`: scoped reads, plus `Bash` where the stage has it.
pub fn allowed_rules(spec: &StageSpec) -> Vec<String> {
    let mut rules = read_rules(spec);
    if allowed_tools(spec.kind, spec.trust).contains(&"Bash") {
        rules.push("Bash".to_string());
    }
    rules
}

pub fn deny_rules(spec: &StageSpec) -> Vec<String> {
    // `Read(path)` denies Grep and Glob as well.
    spec.deny_read
        .iter()
        .map(|p| format!("Read(/{p})"))
        .collect()
}

/// Patterns the stages may never read: every configured App private key and the
/// credential directories of hatbot, ssh and gh.
pub fn default_deny_read<'a>(key_paths: impl IntoIterator<Item = &'a Path>) -> Vec<String> {
    let mut out: Vec<String> = key_paths
        .into_iter()
        .map(|p| p.display().to_string())
        .collect();
    if let Some(d) = directories::BaseDirs::new() {
        let h = d.home_dir();
        for rel in [".config/hatbot/**", ".ssh/**", ".config/gh/**"] {
            out.push(h.join(rel).display().to_string());
        }
    }
    out
}

/// The `--tools` value: the built-in set plus `Write`.
fn tools_flag_value(spec: &StageSpec) -> String {
    let mut t = allowed_tools(spec.kind, spec.trust);
    t.push("Write");
    t.join(",")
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
    let mut allow = allowed_rules(spec);
    allow.extend(
        read_grants(spec)
            .iter()
            .map(|p| format!("Read(/{})", p.display())),
    );
    allow.extend(
        spec.allowed_writes
            .iter()
            // Claude Code ignores `Write(path)`; `Edit(path)` covers the Write tool.
            .map(|p| format!("Edit(/{})", p.display())),
    );
    let json = serde_json::json!({
        "disableAllHooks": true,
        "permissions": { "allow": allow, "deny": deny_rules(spec) },
    });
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
        FLAG_SETTING_SOURCES.to_string(),
        "''".to_string(),
        FLAG_STRICT_MCP.to_string(),
        FLAG_TOOLS.to_string(),
        sh_quote(&tools_flag_value(spec)),
        FLAG_ALLOWED_TOOLS.to_string(),
        sh_quote(&allowed_rules(spec).join(",")),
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

/// `hc run --name` value: `hatbot-<run id tail>-<stage>`, lowercased to `a-z0-9-_` and at most
/// 32 chars. Only the tail of the run id is kept (it ends in the random part, so it stays unique).
fn hc_name(spec: &StageSpec) -> String {
    let id: String = run_root(spec)
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default()
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let prefix = "hatbot-";
    let suffix = format!("-{}", spec.kind.as_str());
    let room = 32usize.saturating_sub(prefix.len() + suffix.len());
    let start = id.len().saturating_sub(room);
    format!("{prefix}{}{suffix}", &id[start..])
}

fn build_command(hc: &Path, spec: &StageSpec, settings: &Path) -> Command {
    let mut cmd = Command::new(hc);
    cmd.arg("run")
        .arg("--name")
        .arg(hc_name(spec))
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
        terminal: hc_name(spec),
        output_exists: spec.output.exists(),
    })
}
