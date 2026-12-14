use clap::{Args, Parser, Subcommand, ValueEnum};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Trust {
    Untrusted,
    Trusted,
}

#[derive(Debug, Clone, Args)]
pub struct ReviewArgs {
    /// PR target, e.g. `ghes:acme/app#7`
    pub target: String,
    #[arg(long, value_enum)]
    pub trust: Trust,
    #[arg(long)]
    pub dry_run: bool,
    #[arg(long)]
    pub force: bool,
}

#[derive(Debug, Clone, Subcommand)]
pub enum Commands {
    Review(ReviewArgs),
}

#[derive(Debug, Parser)]
#[command(name = "hatbot", version)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

pub fn try_parse_from<I, T>(args: I) -> Result<Commands, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    Cli::try_parse_from(args).map(|c| c.command)
}

pub fn parse_from<I, T>(args: I) -> Commands
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    try_parse_from(args).unwrap_or_else(|e| panic!("{e}"))
}
