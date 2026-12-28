use std::sync::Arc;

const REDACTED: &str = "[REDACTED]";

/// Scrubs registered secrets and common API token formats before logs or memory persistence.
#[derive(Debug, Clone, Default)]
pub struct Redactor {
    secrets: Arc<Vec<String>>,
}

impl Redactor {
    pub fn new(secrets: impl IntoIterator<Item = String>) -> Self {
        let mut filtered: Vec<String> = secrets.into_iter().filter(|s| s.len() >= 6).collect();
        // Scrub longer secrets first to prevent partial-substring leaks.
        filtered.sort_by_key(|s| std::cmp::Reverse(s.len()));
        filtered.dedup();
        Self {
            secrets: Arc::new(filtered),
        }
    }

    pub fn redact(&self, input: &str) -> String {
        let mut out = input.to_owned();

        for secret in self.secrets.iter() {
            if out.contains(secret.as_str()) {
                out = out.replace(secret.as_str(), REDACTED);
            }
        }

        out = scrub_prefixed_tokens(&out);
        out = scrub_bearer_tokens(&out);
        out
    }
}

fn scrub_prefixed_tokens(input: &str) -> String {
    const PREFIXES: &[&str] = &[
        "sk-ant-",
        "sk-proj-",
        "sk-",
        "xoxb-",
        "xoxp-",
        "xapp-",
        "ghp_",
        "gho_",
        "github_pat_",
        "AIza",
        "syt_",
    ];

    let mut result = String::with_capacity(input.len());
    let mut rest = input;

    while !rest.is_empty() {
        let next_match = PREFIXES
            .iter()
            .filter_map(|prefix| rest.find(prefix).map(|idx| (idx, *prefix)))
            .min_by_key(|(idx, _)| *idx);

        if let Some((idx, prefix)) = next_match {
            result.push_str(&rest[..idx]);
            let after = &rest[idx..];
            let token_len = after
                .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
                .unwrap_or(after.len());

            if token_len >= prefix.len() + 8 {
                result.push_str(REDACTED);
            } else {
                result.push_str(&after[..token_len]);
            }
            rest = &after[token_len..];
        } else {
            result.push_str(rest);
            break;
        }
    }

    result
}

fn scrub_bearer_tokens(input: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut rest = input;

    while let Some(idx) = rest.find("Bearer ") {
        result.push_str(&rest[..idx + "Bearer ".len()]);
        let after = &rest[idx + "Bearer ".len()..];
        let token_len = after
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';'))
            .unwrap_or(after.len());
        if token_len >= 8 {
            result.push_str(REDACTED);
        } else {
            result.push_str(&after[..token_len]);
        }
        rest = &after[token_len..];
    }

    result.push_str(rest);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_registered_secrets() {
        let redactor = Redactor::new(["my-super-secret-value".to_owned()]);
        let scrubbed = redactor.redact("connecting with token=my-super-secret-value ok");
        assert_eq!(scrubbed, "connecting with token=[REDACTED] ok");
    }

    #[test]
    fn redacts_known_provider_token_prefixes() {
        let redactor = Redactor::default();
        let line = "leak sk-ant-api03-1234567890abcdef and xoxb-111222333444-abcdef and Bearer eyJhbGciOiJIUzI1NiJ9.payload";
        let scrubbed = redactor.redact(line);
        assert_eq!(
            scrubbed,
            "leak [REDACTED] and [REDACTED] and Bearer [REDACTED]"
        );
    }

    #[test]
    fn leaves_normal_text_untouched() {
        let redactor = Redactor::default();
        let line = "job 42 merged staging branch cleanly in 1.2s";
        assert_eq!(redactor.redact(line), line);
    }
}
