#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathGuardMatch {
    SecretFile(String),
    ProtectedKernelPath(String),
}

pub fn inspect_target_paths(
    target_paths: &[String],
    protected_paths: &[String],
) -> Option<PathGuardMatch> {
    let normalized_protected: Vec<String> = protected_paths
        .iter()
        .map(|p| normalize_path(p))
        .filter(|p| !p.is_empty())
        .collect();

    for raw in target_paths {
        let norm = normalize_path(raw);
        if is_secret_path(&norm) {
            return Some(PathGuardMatch::SecretFile(norm));
        }
        for protected in &normalized_protected {
            if matches_prefix(&norm, protected) {
                return Some(PathGuardMatch::ProtectedKernelPath(norm));
            }
        }
    }
    None
}

/// Lexically normalize slashes, `.` segments, and `..` traversal segments without filesystem I/O.
fn normalize_path(raw: &str) -> String {
    let unified = raw.trim().replace('\\', "/");
    let leading_tilde = unified.starts_with("~/") || unified == "~";
    let leading_slash = unified.starts_with('/');

    let mut stack: Vec<&str> = Vec::new();
    for segment in unified.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            if let Some(last) = stack.last()
                && *last != ".."
                && *last != "~"
            {
                stack.pop();
                continue;
            }
            if !leading_slash && !leading_tilde {
                stack.push("..");
            }
            continue;
        }
        stack.push(segment);
    }

    let joined = stack.join("/");
    if leading_slash {
        format!("/{joined}")
    } else {
        joined
    }
}

fn matches_prefix(path: &str, prefix: &str) -> bool {
    if path == prefix {
        return true;
    }
    if let Some(rest) = path.strip_prefix(prefix) {
        return rest.starts_with('/');
    }
    false
}

fn is_secret_path(norm: &str) -> bool {
    let file_name = norm.rsplit('/').next().unwrap_or(norm);

    if matches_prefix(norm, "~/.ssh") || norm.contains("/.ssh/") || norm.ends_with("/.ssh") {
        return true;
    }
    if matches_prefix(norm, "secrets") || norm.contains("/secrets/") || norm.ends_with("/secrets") {
        return true;
    }
    if file_name == "config.local.toml" {
        return true;
    }
    if (file_name == ".env" || file_name.starts_with(".env.")) && file_name != ".env.example" {
        return true;
    }

    std::path::Path::new(file_name)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("pem") || ext.eq_ignore_ascii_case("key"))
}
