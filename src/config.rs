//! Configuration: one `[hosts.<name>]` profile per GitHub host.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use url::Url;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("config file not found: {}", .0.display())]
    Missing(PathBuf),
    #[error("cannot read config file {}: {source}", path.display())]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("invalid config file {}: {message}", path.display())]
    Parse { path: PathBuf, message: String },
    #[error("unknown host `{0}`")]
    UnknownHost(String),
    #[error("no host given and no default_host configured")]
    NoHost,
    #[error("cannot determine the config directory; set HATBOT_CONFIG")]
    NoConfigDir,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub default_host: Option<String>,
    pub hosts: BTreeMap<String, HostProfile>,
    pub finder_model: Option<String>,
    pub reviewer_model: Option<String>,
    pub keep_worktrees: bool,
}

#[derive(Debug, Clone)]
pub struct HostProfile {
    pub api_base_url: Url,
    pub web_base_url: Url,
    pub app_id: u64,
    pub private_key_path: PathBuf,
    pub ca_bundle: Option<PathBuf>,
    pub installation_id: Option<u64>,
    pub allow_approve: bool,
    /// Slug of the GitHub App; its bot user is `<slug>[bot]`. Required for every host.
    pub app_slug: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    default_host: Option<String>,
    #[serde(default)]
    hosts: BTreeMap<String, RawHost>,
    finder_model: Option<String>,
    reviewer_model: Option<String>,
    #[serde(default)]
    keep_worktrees: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHost {
    api_base_url: String,
    web_base_url: String,
    app_id: u64,
    private_key_path: PathBuf,
    ca_bundle: Option<PathBuf>,
    installation_id: Option<u64>,
    #[serde(default = "default_true")]
    allow_approve: bool,
    app_slug: Option<String>,
}

fn default_true() -> bool {
    true
}

fn normalise_api_url(raw: &str) -> Result<Url, url::ParseError> {
    let mut url = Url::parse(raw.trim_end_matches('/'))?;
    let path = url.path().trim_end_matches('/').to_string();
    let is_api_host = url.host_str().is_some_and(|h| {
        h == "api.github.com" || (h.starts_with("api.") && h.ends_with(".ghe.com"))
    });
    let new_path = if is_api_host || path.ends_with("/api/v3") {
        path
    } else {
        format!("{path}/api/v3")
    };
    url.set_path(&format!("{new_path}/"));
    Ok(url)
}

impl Config {
    /// Config path: `HATBOT_CONFIG` if set, else `<config dir>/hatbot/config.toml`.
    pub fn default_path() -> Result<PathBuf, ConfigError> {
        Self::path_from(std::env::var_os("HATBOT_CONFIG")).ok_or(ConfigError::NoConfigDir)
    }

    pub(crate) fn path_from(env: Option<std::ffi::OsString>) -> Option<PathBuf> {
        if let Some(p) = env.filter(|p| !p.is_empty()) {
            return Some(PathBuf::from(p));
        }
        directories::BaseDirs::new().map(|d| d.home_dir().join(".config/hatbot/config.toml"))
    }

    pub fn load(path: &Path) -> Result<Config, ConfigError> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(ConfigError::Missing(path.to_path_buf()));
            }
            Err(source) => {
                return Err(ConfigError::Io {
                    path: path.to_path_buf(),
                    source,
                });
            }
        };
        Self::parse(&text, path)
    }

    pub(crate) fn parse(text: &str, path: &Path) -> Result<Config, ConfigError> {
        let perr = |message: String| ConfigError::Parse {
            path: path.to_path_buf(),
            message,
        };
        let raw: RawConfig = toml::from_str(text).map_err(|e| perr(e.to_string()))?;
        let mut hosts = BTreeMap::new();
        for (name, h) in raw.hosts {
            let api_base_url = normalise_api_url(&h.api_base_url)
                .map_err(|e| perr(format!("hosts.{name}.api_base_url: {e}")))?;
            let web_base_url = Url::parse(&h.web_base_url)
                .map_err(|e| perr(format!("hosts.{name}.web_base_url: {e}")))?;
            let app_slug = h
                .app_slug
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| perr(format!("hosts.{name}.app_slug is required")))?;
            hosts.insert(
                name,
                HostProfile {
                    api_base_url,
                    web_base_url,
                    app_id: h.app_id,
                    private_key_path: h.private_key_path,
                    ca_bundle: h.ca_bundle,
                    installation_id: h.installation_id,
                    allow_approve: h.allow_approve,
                    app_slug,
                },
            );
        }
        Ok(Config {
            default_host: raw.default_host,
            hosts,
            finder_model: raw.finder_model,
            reviewer_model: raw.reviewer_model,
            keep_worktrees: raw.keep_worktrees,
        })
    }

    pub fn resolve_host(
        &self,
        requested: Option<&str>,
    ) -> Result<(&str, &HostProfile), ConfigError> {
        let name = requested
            .or(self.default_host.as_deref())
            .ok_or(ConfigError::NoHost)?;
        self.hosts
            .get_key_value(name)
            .map(|(k, v)| (k.as_str(), v))
            .ok_or_else(|| ConfigError::UnknownHost(name.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn fixture() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/config.toml")
    }

    fn one_host(api: &str) -> String {
        format!(
            "[hosts.h]\napi_base_url = \"{api}\"\nweb_base_url = \"https://ghe.example.com\"\napp_id = 1\nprivate_key_path = \"/k.pem\"\napp_slug = \"my-app\"\n"
        )
    }

    #[test]
    fn ghes_base_url_is_normalised() {
        for input in [
            "https://ghe.example.com/api/v3",
            "https://ghe.example.com/api/v3/",
            "https://ghe.example.com",
        ] {
            let cfg = Config::parse(&one_host(input), Path::new("t.toml")).unwrap();
            assert_eq!(
                cfg.hosts["h"].api_base_url.as_str(),
                "https://ghe.example.com/api/v3/",
                "input {input}"
            );
        }
    }

    #[test]
    fn github_com_api_url_is_not_given_api_v3() {
        let cfg = Config::parse(&one_host("https://api.github.com"), Path::new("t.toml")).unwrap();
        assert_eq!(
            cfg.hosts["h"].api_base_url.as_str(),
            "https://api.github.com/"
        );
    }

    #[test]
    fn loads_fixture() {
        let cfg = Config::load(&fixture()).unwrap();
        assert_eq!(cfg.default_host.as_deref(), Some("github"));
        assert_eq!(cfg.finder_model.as_deref(), Some("sonnet"));
        assert_eq!(cfg.reviewer_model.as_deref(), Some("opus"));
        assert!(cfg.keep_worktrees);
        let gh = &cfg.hosts["github"];
        assert_eq!(gh.app_id, 12345);
        assert_eq!(gh.private_key_path, PathBuf::from("/keys/github.pem"));
        assert!(gh.allow_approve);
        assert_eq!(gh.installation_id, None);
        let ghe = &cfg.hosts["ghe"];
        assert_eq!(ghe.api_base_url.as_str(), "https://ghe.example.com/api/v3/");
        assert_eq!(ghe.ca_bundle, Some(PathBuf::from("/certs/ghe-ca.pem")));
        assert_eq!(ghe.installation_id, Some(99));
        assert!(!ghe.allow_approve);
    }

    #[test]
    fn bare_target_uses_default_host() {
        let cfg = Config::load(&fixture()).unwrap();
        let (name, profile) = cfg.resolve_host(None).unwrap();
        assert_eq!(name, "github");
        assert_eq!(profile.app_id, 12345);
        let (name, _) = cfg.resolve_host(Some("ghe")).unwrap();
        assert_eq!(name, "ghe");
    }

    #[test]
    fn unknown_host_is_an_error() {
        let cfg = Config::load(&fixture()).unwrap();
        match cfg.resolve_host(Some("nope")) {
            Err(ConfigError::UnknownHost(h)) => assert_eq!(h, "nope"),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn bare_target_without_default_is_an_error() {
        let cfg = Config::parse(&one_host("https://api.github.com"), Path::new("t.toml")).unwrap();
        assert!(matches!(cfg.resolve_host(None), Err(ConfigError::NoHost)));
    }

    #[test]
    fn default_host_naming_missing_profile_is_unknown_host() {
        let src = format!(
            "default_host = \"gone\"\n{}",
            one_host("https://api.github.com")
        );
        let cfg = Config::parse(&src, Path::new("t.toml")).unwrap();
        assert!(matches!(cfg.resolve_host(None), Err(ConfigError::UnknownHost(h)) if h == "gone"));
    }

    #[test]
    fn allow_approve_defaults_to_true_and_keep_worktrees_to_false() {
        let cfg = Config::parse(&one_host("https://api.github.com"), Path::new("t.toml")).unwrap();
        assert!(cfg.hosts["h"].allow_approve);
        assert!(!cfg.keep_worktrees);
        assert_eq!(cfg.finder_model, None);
    }

    #[test]
    fn missing_file_is_missing_error() {
        let p = PathBuf::from("/definitely/not/here/config.toml");
        match Config::load(&p) {
            Err(ConfigError::Missing(got)) => assert_eq!(got, p),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn invalid_toml_is_parse_error() {
        assert!(matches!(
            Config::parse("hosts = [", Path::new("t.toml")),
            Err(ConfigError::Parse { .. })
        ));
    }

    #[test]
    fn env_var_overrides_default_path() {
        let p = Config::path_from(Some("/x/y.toml".into()));
        assert_eq!(p, Some(PathBuf::from("/x/y.toml")));
    }

    #[test]
    fn default_path_is_dot_config_under_home() {
        let home = directories::BaseDirs::new()
            .unwrap()
            .home_dir()
            .to_path_buf();
        assert_eq!(
            Config::path_from(None),
            Some(home.join(".config/hatbot/config.toml"))
        );
    }

    #[test]
    fn ghec_data_residency_url_is_not_given_api_v3() {
        let cfg =
            Config::parse(&one_host("https://api.tenant.ghe.com"), Path::new("t.toml")).unwrap();
        assert_eq!(
            cfg.hosts["h"].api_base_url.as_str(),
            "https://api.tenant.ghe.com/"
        );
    }

    #[test]
    fn app_slug_is_required_on_load() {
        let src = one_host("https://api.github.com").replace("app_slug = \"my-app\"\n", "");
        let err = Config::parse(&src, Path::new("t.toml")).unwrap_err();
        assert!(
            err.to_string().contains("hosts.h.app_slug is required"),
            "{err}"
        );
        let blank = one_host("https://api.github.com").replace("my-app", " ");
        assert!(Config::parse(&blank, Path::new("t.toml")).is_err());
        let cfg = Config::parse(&one_host("https://api.github.com"), Path::new("t.toml")).unwrap();
        assert_eq!(cfg.hosts["h"].app_slug, "my-app");
    }
}
