# hatbot

hatbot reviews one GitHub pull request per run, from the command line, using
Claude Code.

For each PR it:

1. Authenticates as a GitHub App you created on that host and reads the PR,
   its diff, and its existing reviews and threads.
2. Fetches the PR head into a local cache and checks it out in a detached
   worktree.
3. Runs stage 1 (the finder), a Claude Code instance that reads the code and
   writes a markdown report.
4. Runs stage 2 (the reviewer), a separate Claude Code instance that gets the
   report and the PR context, edits the report, and writes the review as
   JSON. It does not see stage 1's conversation.
5. Validates the review, then posts it (comments, request changes, or
   approve). Only the hatbot process talks to GitHub. The App token is never
   given to a Claude instance.

It works with github.com, GitHub Enterprise Server, and GitHub Enterprise
Cloud with EMU. Each host gets its own config profile.

## Requirements

- Rust (edition 2024) to build: `cargo build --release`
- Claude Code (`claude`), already logged in
- herdr-core (`hc`), installed and on `PATH`
- git
- A GitHub App on each host you want to review on (below)

## Create a GitHub App per host

A GitHub App cannot span hosts. Create one on github.com, one on each GHES
instance, and one for each EMU enterprise. For each App:

- Repository permissions:
  - Pull requests: read and write
  - Contents: read
  - Metadata: read
- Install it on the repositories you want reviewed.
- Generate a private key (a PEM file) and keep it on your machine, outside
  any repository.
- Note the App id and the App slug (the bot user is `<slug>[bot]`).

## Configuration

hatbot reads `~/.config/hatbot/config.toml`. Set `HATBOT_CONFIG` to use a
different file. A full example is in
[docs/config.example.toml](docs/config.example.toml).

Top-level keys (all optional):

- `default_host`: the host used when a target omits it
- `finder_model`, `reviewer_model`: passed to Claude Code, one per stage
- `keep_worktrees`: keep the worktree after a successful post (default
  `false`; failed runs always keep theirs)

Per host, under `[hosts.<name>]`:

| Key | Required | Meaning |
| --- | --- | --- |
| `api_base_url` | yes | `https://api.github.com`, or `https://<host>/api/v3` for GHES, or your EMU API URL |
| `web_base_url` | yes | Used to build the review URL that is printed |
| `app_id` | yes | The App's id on that host |
| `private_key_path` | yes | Path to the App's PEM key |
| `app_slug` | yes | The App's slug (its bot user is `<slug>[bot]`); needed to recognise its own earlier reviews. hatbot fails at startup without it |
| `ca_bundle` | no | Extra trusted CA certificates for that host |
| `installation_id` | no | Skips the per-repo installation lookup |
| `allow_approve` | no | Default `true`. Set `false` to stop the reviewer from choosing `APPROVE` |

Unknown keys are rejected when the config loads.

## Usage

```
hatbot review [<host>:]<owner/repo>#<number> --trust <untrusted|trusted> [--dry-run] [--force]
```

Example:

```
hatbot review ghes:acme/app#7 --trust untrusted
```

`<host>` is a profile name from your config. Leave it out to use
`default_host`. Exactly one PR is reviewed per run.

- `--trust` is required. You choose it for each PR; hatbot does not guess
  from the author or fork status.
- `--dry-run` runs both stages and prints the review payload without posting
  anything.
- `--force` posts even if the App already reviewed this head SHA. Without it,
  hatbot prints the earlier review and stops.

hatbot also refuses a PR whose diff is over 3,000 lines, and it will not post
if the PR head moved while the review ran (the run is marked stale).

### What `--trust` allows

- `untrusted`: no network and no shell. The stages get Read, Grep, and Glob
  limited to the worktree and their own run-directory files, plus Write to
  their output files. The built-in tool list is restricted, so Bash,
  WebFetch, and WebSearch are not available at all.
- `trusted`: the stage 1 finder also gets Bash, with network access and your
  local credentials, so it can run the project's tests and linters. Use it
  only for code you are willing to execute. Stage 2 never gets Bash.

Under both levels hatbot starts Claude Code with no user, project, or local
settings, no MCP servers, and hooks disabled, so a PR cannot add its own. The
App private keys, `~/.config/hatbot`, `~/.ssh`, and `~/.config/gh` are denied
to the stages.

Stage 2 can additionally write its own two output files and nothing else.

## Where things live

One hatbot process per database is expected. At startup hatbot marks runs (and stages)
that have been `running` for more than 5 hours as `failed` ("interrupted"), on the
assumption that their process died.

- Database: `~/.local/share/hatbot/hatbot.db` (SQLite). Set `HATBOT_DB` to
  use another path. It records runs, stages, and what was posted. It stores
  no tokens, keys, diffs, or report contents.
- Runs: `~/.cache/hatbot/runs/<run id>/`, holding `context.json`,
  `diff.patch`, the stage prompts, `report.md`, `review.json`, and
  `worktree/`.
- Repo cache: `~/.cache/hatbot/repos/<host>/<owner>/<repo>.git`, a bare
  clone that each run fetches the PR head into.

## Development

```
cargo test
cargo clippy --all-targets -- -D warnings
```
