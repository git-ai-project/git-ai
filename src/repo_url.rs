use url::Url;

pub(crate) fn native_git_scheme(scheme: &str) -> bool {
    ["ssh", "git", "git+ssh", "ssh+git"]
        .iter()
        .any(|s| scheme.eq_ignore_ascii_case(s))
}

/// Normalize repo URL to canonical HTTPS format
/// Accepts: HTTPS, HTTP, SSH (scp-like user@host:path or ssh://), git:// URLs
/// Returns: Canonical HTTPS URL without credentials, .git suffix, or trailing slash
pub fn normalize_repo_url(url_str: &str) -> Result<String, String> {
    let url_str = url_str.trim();

    if !url_str.contains("://")
        && let Some((authority, path)) = split_scp_remote(url_str)
    {
        let host = authority.rsplit('@').next().unwrap_or(authority);
        return normalize_ssh_url(host, path);
    }

    // Parse as URL
    let url = Url::parse(url_str).map_err(|e| format!("Invalid URL: {}", e))?;

    // Validate scheme
    let scheme = url.scheme();
    let native = native_git_scheme(scheme);
    if !native && !matches!(scheme, "https" | "http") {
        return Err(format!("Unsupported URL scheme: {}", scheme));
    }

    // Extract host
    let host = url.host_str().ok_or("URL must have a host")?;

    if native && (url.query().is_some() || url.fragment().is_some()) {
        return normalize_ssh_url(host, &url[url::Position::BeforePath..]);
    }

    // Normalize path: remove .git suffix and trailing slash
    let path = url.path().trim_end_matches('/').trim_end_matches(".git");

    // Build canonical HTTPS URL
    let canonical = format!("https://{}{}", host, path);

    // Validate the normalized URL
    validate_normalized_url(&canonical)?;

    Ok(canonical)
}

/// Validate that normalized URL is a proper HTTPS URL
fn validate_normalized_url(url_str: &str) -> Result<(), String> {
    let url = Url::parse(url_str).map_err(|e| format!("Failed to parse normalized URL: {}", e))?;

    if url.scheme() != "https" {
        return Err("Normalized URL must be HTTPS".to_string());
    }

    if url.host_str().is_none() {
        return Err("Normalized URL must have a valid host".to_string());
    }

    // Ensure path is not empty (at minimum /)
    if url.path().is_empty() || url.path() == "/" {
        return Err("Normalized URL must have a path (repo identifier)".to_string());
    }

    Ok(())
}

/// Parse Git's [user@]host:path form, including bracketed IPv6 hosts.
pub(crate) fn split_scp_remote(value: &str) -> Option<(&str, &str)> {
    let (authority, path) = value.split_once(':')?;
    if authority.is_empty() || authority.contains(['/', '\\']) {
        return None;
    }
    let host = authority.rsplit('@').next()?;
    if host.starts_with('[') && !host.contains(']') {
        let end = value.find("]:")?;
        return Some((&value[..=end], &value[end + 2..]));
    }
    // Git accepts host:path without a username. Drive paths and remote
    // helpers must still match their original spelling.
    if path.starts_with(':')
        || (authority.len() == 1
            && authority.as_bytes()[0].is_ascii_alphabetic()
            && (cfg!(windows) || path.starts_with(['/', '\\'])))
    {
        return None;
    }
    Some((authority, path))
}

/// Normalize SSH scp-like URL (user@host:path) to HTTPS
fn normalize_ssh_url(host: &str, path: &str) -> Result<String, String> {
    if host.is_empty() || path.is_empty() {
        return Err("Invalid SSH URL format".to_string());
    }

    // Normalize path
    let path = path
        .trim_start_matches('/')
        .trim_end_matches('/')
        .trim_end_matches(".git");

    // Preserve literal native delimiters in the metric tag rather than
    // turning part of the path into a URL query or fragment.
    let canonical = if path.contains(['?', '#']) {
        let escaped = path.replace('?', "%3F").replace('#', "%23");
        format!("https://{host}/{escaped}")
    } else {
        format!("https://{host}/{path}")
    };

    // Validate the normalized URL
    validate_normalized_url(&canonical)?;

    Ok(canonical)
}

/// Resolve a normalized repo URL from an already-opened Repository.
///
/// Finds the default remote and normalizes its URL to canonical HTTPS format.
/// Returns None if there is no remote or the URL cannot be normalized.
pub fn resolve_repo_url_from_repo(repo: &crate::git::repository::Repository) -> Option<String> {
    let remotes = repo.remotes_with_urls().ok()?;
    let (_, url) = remotes
        .iter()
        .find(|(name, _)| name == "origin")
        .or_else(|| remotes.first())?;
    normalize_repo_url(url).ok()
}

/// Resolve a normalized repo URL from a filesystem path.
///
/// Opens the git repository at `work_dir` (or discovers it by walking up),
/// finds the default remote, and normalizes its URL to canonical HTTPS format.
/// Returns None if the path is not in a git repo, has no remote, or the URL
/// cannot be normalized.
pub fn resolve_repo_url_from_path(work_dir: &std::path::Path) -> Option<String> {
    let repo = crate::git::repository::discover_repository_in_path_no_git_exec(work_dir).ok()?;
    resolve_repo_url_from_repo(&repo)
}

#[cfg(test)]
mod tests {
    use super::normalize_repo_url;

    #[test]
    fn test_normalize_repo_url_https() {
        assert_eq!(
            normalize_repo_url("https://github.com/user/repo").unwrap(),
            "https://github.com/user/repo"
        );
        assert_eq!(
            normalize_repo_url("https://github.com/user/repo.git").unwrap(),
            "https://github.com/user/repo"
        );
        assert_eq!(
            normalize_repo_url("https://github.com/user/repo/").unwrap(),
            "https://github.com/user/repo"
        );
        assert_eq!(
            normalize_repo_url("https://gitlab.com/group/subgroup/repo.git/").unwrap(),
            "https://gitlab.com/group/subgroup/repo"
        );
    }

    #[test]
    fn test_normalize_repo_url_ssh() {
        assert_eq!(
            normalize_repo_url("git@github.com:user/repo.git").unwrap(),
            "https://github.com/user/repo"
        );
        assert_eq!(
            normalize_repo_url("ssh://git@github.com/user/repo.git").unwrap(),
            "https://github.com/user/repo"
        );
        assert_eq!(
            normalize_repo_url("alice@github.com:org/repo").unwrap(),
            "https://github.com/org/repo"
        );
        assert_eq!(
            normalize_repo_url("git@gitlab.com:group/subgroup/repo").unwrap(),
            "https://gitlab.com/group/subgroup/repo"
        );
        assert_eq!(
            normalize_repo_url("git@bitbucket.org:user/repo.git").unwrap(),
            "https://bitbucket.org/user/repo"
        );
    }

    #[test]
    fn test_normalize_repo_url_git_protocol() {
        assert_eq!(
            normalize_repo_url("git://github.com/user/repo.git").unwrap(),
            "https://github.com/user/repo"
        );
    }

    #[test]
    fn test_normalize_repo_url_http_upgrade() {
        assert_eq!(
            normalize_repo_url("http://github.com/user/repo").unwrap(),
            "https://github.com/user/repo"
        );
        assert_eq!(
            normalize_repo_url("https://token@github.com/user/repo").unwrap(),
            "https://github.com/user/repo"
        );
    }

    #[test]
    fn test_normalize_repo_url_invalid() {
        assert!(normalize_repo_url("not-a-url").is_err());
        assert!(normalize_repo_url("https://").is_err());
        assert!(normalize_repo_url("ftp://example.com/repo").is_err());
        assert!(normalize_repo_url("git@github.com").is_err()); // missing :path
    }

    #[test]
    fn scp_repository_policy_urls_survive_metric_normalization() {
        for (raw, normalized) in [
            ("mirror:org/private.git", "https://mirror/org/private"),
            ("[2001:db8::1]:org/r.git", "https://[2001:db8::1]/org/r"),
            ("git@[2001:db8::1]:org/r.git", "https://[2001:db8::1]/org/r"),
        ] {
            assert_eq!(normalize_repo_url(raw).unwrap(), normalized);
        }
        for local in ["C:/repos/local", "./mirror:local", "helper::local"] {
            assert!(normalize_repo_url(local).is_err());
        }
    }

    #[test]
    fn test_normalize_repo_url_ssh_scp_edge_cases() {
        // SSH URL with leading slash in path
        assert_eq!(
            normalize_repo_url("git@github.com:/user/repo").unwrap(),
            "https://github.com/user/repo"
        );

        // SSH URL with multiple path segments
        assert_eq!(
            normalize_repo_url("git@gitlab.example.com:group/subgroup/nested/repo").unwrap(),
            "https://gitlab.example.com/group/subgroup/nested/repo"
        );
    }

    #[test]
    fn test_normalize_repo_url_empty_or_invalid_ssh() {
        // Missing path after colon
        let result = normalize_repo_url("git@github.com:");
        assert!(result.is_err());

        // Empty string
        let result = normalize_repo_url("");
        assert!(result.is_err());

        // Only whitespace
        let result = normalize_repo_url("   ");
        assert!(result.is_err());
    }

    #[test]
    fn test_normalize_repo_url_with_credentials() {
        // HTTPS with user credentials should strip them
        assert_eq!(
            normalize_repo_url("https://user:pass@github.com/user/repo").unwrap(),
            "https://github.com/user/repo"
        );

        // HTTPS with token
        assert_eq!(
            normalize_repo_url("https://oauth2:token123@gitlab.com/user/repo").unwrap(),
            "https://gitlab.com/user/repo"
        );
    }

    #[test]
    fn test_normalize_repo_url_with_port() {
        // HTTPS with custom port
        assert_eq!(
            normalize_repo_url("https://github.com:443/user/repo").unwrap(),
            "https://github.com/user/repo"
        );

        // SSH URL with port
        assert_eq!(
            normalize_repo_url("ssh://git@github.com:22/user/repo.git").unwrap(),
            "https://github.com/user/repo"
        );
    }

    #[test]
    fn test_normalize_repo_url_no_path() {
        // URL with no path (just host)
        let result = normalize_repo_url("https://github.com");
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("path"));

        // URL with only slash
        let result = normalize_repo_url("https://github.com/");
        assert!(result.is_err());
    }

    #[test]
    fn test_normalize_repo_url_complex_paths() {
        // Multiple .git suffixes (strips all at the end)
        assert_eq!(
            normalize_repo_url("https://github.com/user/repo.git.git").unwrap(),
            "https://github.com/user/repo"
        );

        // Path with underscores and dashes
        assert_eq!(
            normalize_repo_url("https://github.com/my-org/my_repo-123").unwrap(),
            "https://github.com/my-org/my_repo-123"
        );

        // Path with dots (not .git)
        assert_eq!(
            normalize_repo_url("https://github.com/user/repo.v2").unwrap(),
            "https://github.com/user/repo.v2"
        );

        // Nested paths
        assert_eq!(
            normalize_repo_url("https://gitlab.com/group/subgroup/project.git").unwrap(),
            "https://gitlab.com/group/subgroup/project"
        );
    }

    #[test]
    fn test_validate_normalized_url() {
        use super::validate_normalized_url;

        // Valid HTTPS URL with path
        assert!(validate_normalized_url("https://github.com/user/repo").is_ok());

        // Missing HTTPS scheme
        assert!(validate_normalized_url("http://github.com/user/repo").is_err());

        // No path
        assert!(validate_normalized_url("https://github.com").is_err());
        assert!(validate_normalized_url("https://github.com/").is_err());
    }

    #[test]
    fn test_normalize_ssh_url_edge_cases() {
        use super::normalize_ssh_url;

        // Valid SSH path with trailing slash
        assert_eq!(
            normalize_ssh_url("github.com", "user/repo/").unwrap(),
            "https://github.com/user/repo"
        );

        // Empty host
        assert!(normalize_ssh_url("", "user/repo").is_err());

        // Empty path
        assert!(normalize_ssh_url("github.com", "").is_err());

        // Path with .git suffix
        assert_eq!(
            normalize_ssh_url("gitlab.com", "group/repo.git").unwrap(),
            "https://gitlab.com/group/repo"
        );
    }

    #[test]
    fn test_normalize_repo_url_whitespace_handling() {
        // Leading/trailing whitespace
        assert_eq!(
            normalize_repo_url("  https://github.com/user/repo  ").unwrap(),
            "https://github.com/user/repo"
        );

        // Whitespace around SSH URL
        assert_eq!(
            normalize_repo_url("  git@github.com:user/repo.git  ").unwrap(),
            "https://github.com/user/repo"
        );
    }

    #[test]
    fn test_normalize_repo_url_unsupported_schemes() {
        assert!(normalize_repo_url("ftp://example.com/repo").is_err());
        assert!(normalize_repo_url("file:///local/path").is_err());
        assert!(normalize_repo_url("svn://example.com/repo").is_err());
    }
}
