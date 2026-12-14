use std::fmt;
use std::str::FromStr;

/// A pull request target: `[<host>:]<owner/repo>#<number>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub host: Option<String>,
    pub owner: String,
    pub repo: String,
    pub number: u64,
}

/// Error returned when a target string cannot be parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetError(String);

impl fmt::Display for TargetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid target: {}", self.0)
    }
}

impl std::error::Error for TargetError {}

impl FromStr for Target {
    type Err = TargetError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let err = |m: &str| {
            TargetError(format!(
                "{m} (expected [<host>:]<owner/repo>#<number>): {s:?}"
            ))
        };

        let (host, rest) = match s.split_once(':') {
            Some((h, r)) => {
                if h.is_empty() {
                    return Err(err("empty host"));
                }
                (Some(h.to_string()), r)
            }
            None => (None, s),
        };

        let (slug, num) = rest
            .split_once('#')
            .ok_or_else(|| err("missing #<number>"))?;
        let number: u64 = num
            .parse()
            .map_err(|_| err("number is not a valid integer"))?;
        if number == 0 {
            return Err(err("number must be greater than 0"));
        }

        let mut parts = slug.split('/');
        match (parts.next(), parts.next(), parts.next()) {
            (Some(owner), Some(repo), None) if !owner.is_empty() && !repo.is_empty() => {
                Ok(Target {
                    host,
                    owner: owner.to_string(),
                    repo: repo.to_string(),
                    number,
                })
            }
            _ => Err(err("expected exactly <owner>/<repo>")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bare_form() {
        let t: Target = "acme/app#7".parse().unwrap();
        assert_eq!(
            (
                t.host.as_deref(),
                t.owner.as_str(),
                t.repo.as_str(),
                t.number
            ),
            (None, "acme", "app", 7)
        );
    }
    #[test]
    fn parses_host_prefixed_form() {
        let t: Target = "ghes:acme/app#7".parse().unwrap();
        assert_eq!(t.host.as_deref(), Some("ghes"));
    }
    #[test]
    fn rejects_missing_number_and_extra_slashes() {
        assert!("acme/app".parse::<Target>().is_err());
        assert!("acme/app/x#1".parse::<Target>().is_err());
        assert!("acme/app#0".parse::<Target>().is_err());
        assert!("acme/app#abc".parse::<Target>().is_err());
    }
}
