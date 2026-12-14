use std::path::PathBuf;
use std::process::ExitCode;

use hatbot::cli::{Commands, try_parse_from};
use hatbot::config::Config;
use hatbot::orchestrate::{print_outcome, run_review};
use hatbot::store::{Store, default_db_path};

/// Find `name` on PATH, the way a shell's `which` would.
fn which(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .map(|d| d.join(name))
        .find(|p| {
            p.metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

#[tokio::main]
async fn main() -> ExitCode {
    let cmd = try_parse_from(std::env::args_os()).unwrap_or_else(|e| e.exit());
    match go(cmd).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("error: {msg}");
            ExitCode::FAILURE
        }
    }
}

async fn go(cmd: Commands) -> Result<(), String> {
    let Commands::Review(args) = cmd;
    let config_path = match env_path("HATBOT_CONFIG") {
        Some(p) => p,
        None => Config::default_path().map_err(|e| e.to_string())?,
    };
    let cfg = Config::load(&config_path).map_err(|e| e.to_string())?;
    let db_path = env_path("HATBOT_DB")
        .or_else(default_db_path)
        .ok_or("cannot determine the home directory; set HATBOT_DB")?;
    let store = Store::open(&db_path).map_err(|e| e.to_string())?;
    let hc: PathBuf = which("hc").ok_or("`hc` was not found on PATH")?;
    let outcome = run_review(&args, &cfg, &store, &hc)
        .await
        .map_err(|e| e.chain())?;
    print_outcome(&outcome);
    Ok(())
}
