//! Credential redaction for anything that is logged, stored or displayed.

const MASK: &str = "[redacted]";

/// Prefixes of widely used credential formats, with the minimum length of the
/// token (prefix included) before it is treated as one.
const PREFIXES: &[(&str, usize)] = &[
    ("sk-", 20),
    ("ghp_", 20),
    ("gho_", 20),
    ("ghs_", 20),
    ("ghu_", 20),
    ("github_pat_", 24),
    ("AKIA", 20),
    ("AIza", 30),
    ("xoxb-", 20),
    ("xoxp-", 20),
    ("glpat-", 20),
    ("eyJ", 60),
];

/// Replaces known secret values and strings shaped like credentials.
#[derive(Clone, Default)]
pub struct Redactor {
    secrets: Vec<String>,
}

impl std::fmt::Debug for Redactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Redactor({} secrets)", self.secrets.len())
    }
}

impl Redactor {
    /// Values shorter than 8 characters are ignored: masking them would
    /// mangle ordinary text without protecting anything.
    pub fn new(secrets: impl IntoIterator<Item = String>) -> Self {
        let mut secrets: Vec<_> = secrets.into_iter().filter(|s| s.len() >= 8).collect();
        secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        secrets.dedup();
        Self { secrets }
    }

    /// Collects the values of environment variables that look like secrets.
    pub fn from_env(extra_names: &[String]) -> Self {
        Self::new(
            std::env::vars_os()
                .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
                .filter_map(|(k, v)| {
                    if is_secret_name(&k) || extra_names.contains(&k) {
                        Some(v)
                    } else {
                        password_in(&v).map(String::from)
                    }
                }),
        )
    }

    pub fn redact(&self, text: &str) -> String {
        let mut out = text.to_string();
        for secret in &self.secrets {
            if out.contains(secret.as_str()) {
                out = out.replace(secret.as_str(), MASK);
            }
        }
        mask_shaped(&out)
    }
}

/// The password in `scheme://user:password@host`.
fn password_in(url: &str) -> Option<&str> {
    let (_, rest) = url.split_once("://")?;
    let place = rest.split(['/', '?']).next()?;
    let (login, _) = place.rsplit_once('@')?;
    login.split_once(':').map(|(_, password)| password)
}

/// Whether an environment variable name suggests that its value is a secret.
pub fn is_secret_name(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    [
        "API_KEY",
        "APIKEY",
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "PRIVATE_KEY",
        "CREDENTIAL",
    ]
    .iter()
    .any(|part| name.contains(part))
        || ["_KEY", "_PASS", "_PAT", "_PWD", "_PASSPHRASE", "_COOKIE"]
            .iter()
            .any(|end| name.ends_with(end))
}

fn mask_shaped(text: &str) -> String {
    let is_token = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(is_token) {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let end = rest.find(|c| !is_token(c)).unwrap_or(rest.len());
        let word = &rest[..end];
        let secret = PREFIXES
            .iter()
            .any(|(p, min)| word.starts_with(p) && word.len() >= *min);
        out.push_str(if secret { MASK } else { word });
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_known_values_and_credential_shapes_only() {
        let r = Redactor::new(["hunter2-hunter2".to_string(), "short".to_string()]);
        let text =
            r.redact("a=hunter2-hunter2 b=short c=\"sk-abcdefghijklmnopqrstu\" d=sk-learn é");
        assert_eq!(text, "a=[redacted] b=short c=\"[redacted]\" d=sk-learn é");
    }

    #[test]
    fn recognises_secret_variable_names() {
        assert!(is_secret_name("AGENTROUTER_API_KEY") && is_secret_name("gh_token"));
        assert!(is_secret_name("STRIPE_KEY") && is_secret_name("AZURE_DEVOPS_EXT_PAT"));
        assert_eq!(password_in("postgres://me:hunter2@db/x"), Some("hunter2"));
        assert_eq!(password_in("https://example.com/a:b@c"), None);
        assert!(!is_secret_name("OLDPWD") && !is_secret_name("KEYBOARD"));
        assert!(!is_secret_name("PATH") && !is_secret_name("CARGO_HOME"));
    }
}
