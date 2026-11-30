use std::collections::HashSet;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result};
use chrono::{DateTime, Local};
use rayon::prelude::*;

use crate::model::{BranchLog, Commit, DiffStat, ProjectLog, RepoOrigin};
use crate::period::TimeRange;

pub fn default_author() -> Option<String> {
    Command::new("git")
        .args(["config", "--global", "user.name"])
        .output()
        .ok()
        .and_then(|out| {
            if out.status.success() {
                String::from_utf8(out.stdout)
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            } else {
                None
            }
        })
}

fn list_branches(repo: &Path) -> Result<Vec<String>> {
    let output = Command::new("git")
        .args([
            "-C",
            &repo.to_string_lossy(),
            "branch",
            "--format=%(refname:short)",
        ])
        .output()
        .context("Failed to run git branch")?;

    if !output.status.success() {
        return Ok(vec![]);
    }

    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|l| sanitize_control(l.trim()))
        .filter(|l| !l.is_empty())
        .collect())
}

/// Build the argument vector for the per-branch `git log` call.
///
/// The branch name is placed after `--end-of-options` so git always treats it
/// as a positional revision. A malicious repository can carry refs whose names
/// begin with a dash (e.g. `--output=/path`); without the separator such a ref
/// would be parsed as a git flag when it flows in from `git branch`.
fn build_log_args(
    repo: &Path,
    branch: &str,
    range: &TimeRange,
    author: Option<&str>,
    with_stat: bool,
) -> Vec<String> {
    let mut args = vec![
        "-C".to_string(),
        repo.to_string_lossy().to_string(),
        "log".to_string(),
        format!("--after={}", range.since.to_rfc3339()),
        "--format=%h%x00%s%x00%aI%x00%cI".to_string(),
        "--no-merges".to_string(),
    ];

    if with_stat {
        args.push("--numstat".to_string());
    }

    if let Some(until) = &range.until {
        args.push(format!("--before={}", until.to_rfc3339()));
    }

    if let Some(author) = author {
        args.push(format!("--author={author}"));
    }

    args.push("--end-of-options".to_string());
    args.push(branch.to_string());

    args
}

fn log_branch(
    repo: &Path,
    branch: &str,
    range: &TimeRange,
    author: Option<&str>,
    with_stat: bool,
) -> Result<(Vec<Commit>, Option<DiffStat>, HashSet<String>)> {
    let args = build_log_args(repo, branch, range, author, with_stat);

    let output = Command::new("git")
        .args(&args)
        .output()
        .context("Failed to run git log")?;

    if !output.status.success() {
        return Ok((vec![], None, HashSet::new()));
    }

    let now = Local::now();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let (commits, branch_files) = parse_log_output(&stdout, now, with_stat);

    let branch_stat = if with_stat && !commits.is_empty() {
        let insertions: u32 = commits
            .iter()
            .filter_map(|c| c.diff_stat.as_ref())
            .map(|s| s.insertions)
            .sum();
        let deletions: u32 = commits
            .iter()
            .filter_map(|c| c.diff_stat.as_ref())
            .map(|s| s.deletions)
            .sum();
        Some(DiffStat {
            files_changed: branch_files.len() as u32,
            insertions,
            deletions,
        })
    } else {
        None
    };

    Ok((commits, branch_stat, branch_files))
}

fn parse_log_output(
    stdout: &str,
    now: DateTime<Local>,
    with_stat: bool,
) -> (Vec<Commit>, HashSet<String>) {
    let mut commits = Vec::new();
    let mut branch_files = HashSet::new();
    let mut current_insertions: u32 = 0;
    let mut current_deletions: u32 = 0;
    let mut current_files: u32 = 0;

    for line in stdout.lines() {
        if line.is_empty() {
            continue;
        }
        if line.contains('\0') {
            // Finalize previous commit's stat
            if with_stat {
                if let Some(prev) = commits.last_mut() {
                    let prev: &mut Commit = prev;
                    if current_files > 0 {
                        prev.diff_stat = Some(DiffStat {
                            files_changed: current_files,
                            insertions: current_insertions,
                            deletions: current_deletions,
                        });
                    }
                }
            }
            current_insertions = 0;
            current_deletions = 0;
            current_files = 0;

            if let Some(commit) = parse_commit_line(line, now) {
                commits.push(commit);
            }
        } else if with_stat {
            if let Some((ins, del, path)) = parse_numstat_line(line) {
                current_insertions += ins;
                current_deletions += del;
                current_files += 1;
                branch_files.insert(path);
            }
        }
    }

    // Finalize last commit
    if with_stat {
        if let Some(last) = commits.last_mut() {
            if current_files > 0 {
                last.diff_stat = Some(DiffStat {
                    files_changed: current_files,
                    insertions: current_insertions,
                    deletions: current_deletions,
                });
            }
        }
    }

    (commits, branch_files)
}

fn parse_numstat_line(line: &str) -> Option<(u32, u32, String)> {
    let parts: Vec<&str> = line.split('\t').collect();
    if parts.len() != 3 {
        return None;
    }
    let ins = parts[0].parse::<u32>().unwrap_or(0);
    let del = parts[1].parse::<u32>().unwrap_or(0);
    Some((ins, del, parts[2].to_string()))
}

/// Remove terminal control characters from untrusted git output (commit
/// subjects, ref names) at ingestion, so no downstream renderer can be tricked
/// into emitting escape sequences to the terminal by a crafted repository.
fn sanitize_control(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

fn parse_commit_line(line: &str, now: DateTime<Local>) -> Option<Commit> {
    let parts: Vec<&str> = line.splitn(4, '\0').collect();
    if parts.len() != 4 {
        return None;
    }

    let time = DateTime::parse_from_rfc3339(parts[2])
        .ok()?
        .with_timezone(&Local);
    let committer_time = DateTime::parse_from_rfc3339(parts[3])
        .ok()?
        .with_timezone(&Local);

    let message = sanitize_control(parts[1]);
    let commit_type = detect_commit_type(&message);

    Some(Commit {
        hash: parts[0].to_string(),
        message,
        commit_type,
        relative_time: format_relative(now, time),
        time,
        committer_time,
        url: None,
        diff_stat: None,
    })
}

fn detect_commit_type(message: &str) -> Option<String> {
    let prefix = message.split([':', '(']).next()?;
    let trimmed = prefix.trim();
    let is_kebab_case = !trimmed.is_empty()
        && trimmed
            .split('-')
            .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_lowercase()));
    if is_kebab_case {
        Some(trimmed.to_string())
    } else {
        None
    }
}

fn format_relative(now: DateTime<Local>, then: DateTime<Local>) -> String {
    let duration = now.signed_duration_since(then);
    let mins = duration.num_minutes();

    if mins < 1 {
        "just now".to_string()
    } else if mins < 60 {
        format!("{mins}m ago")
    } else if mins < 1440 {
        format!("{}h ago", duration.num_hours())
    } else {
        format!("{}d ago", duration.num_days())
    }
}

fn get_remote_url(repo: &Path) -> Option<String> {
    let output = Command::new("git")
        .args(["-C", &repo.to_string_lossy(), "remote", "get-url", "origin"])
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let url = String::from_utf8(output.stdout).ok()?.trim().to_string();
    if url.is_empty() {
        None
    } else {
        Some(url)
    }
}

fn extract_hostname(url: &str) -> Option<&str> {
    // SSH: git@github.com:user/repo.git
    if let Some(rest) = url.strip_prefix("git@") {
        return rest.split(':').next();
    }
    // SSH variant: ssh://git@host/...
    if let Some(rest) = url.strip_prefix("ssh://") {
        let after_at = rest.split('@').next_back()?;
        return after_at
            .split('/')
            .next()
            .map(|h| h.split(':').next().unwrap_or(h));
    }
    // HTTPS: https://github.com/user/repo.git
    if url.starts_with("https://") || url.starts_with("http://") {
        let without_scheme = url.split("://").nth(1)?;
        let after_auth = without_scheme.split('@').next_back()?;
        return after_auth.split('/').next();
    }
    None
}

fn classify_host(hostname: &str) -> RepoOrigin {
    let lower = hostname.to_lowercase();
    if lower == "github.com" {
        RepoOrigin::GitHub
    } else if lower == "gitlab.com" {
        RepoOrigin::GitLab
    } else if lower == "bitbucket.org" {
        RepoOrigin::Bitbucket
    } else if lower.contains("gitlab") {
        RepoOrigin::GitLabSelfHosted
    } else {
        RepoOrigin::Custom(hostname.to_string())
    }
}

/// Remove any `user:token@` userinfo from an http(s) URL's authority.
///
/// Remote URLs such as `https://user:TOKEN@github.com/org/repo.git` are common
/// for CI checkouts and PAT-based clones. Without stripping, the token would
/// surface in every generated commit/branch link — i.e. in JSON output and in
/// the clipboard text produced for stand-ups.
fn strip_userinfo(url: &str) -> String {
    let (scheme, rest) = if let Some(r) = url.strip_prefix("https://") {
        ("https://", r)
    } else if let Some(r) = url.strip_prefix("http://") {
        ("http://", r)
    } else {
        return url.to_string();
    };

    let authority_end = rest.find('/').unwrap_or(rest.len());
    let (authority, path) = rest.split_at(authority_end);

    match authority.rsplit_once('@') {
        Some((_creds, host)) => format!("{scheme}{host}{path}"),
        None => url.to_string(),
    }
}

/// Convert a git remote URL (SSH or HTTPS) into a browser-friendly HTTPS URL.
pub fn remote_to_browser_url(raw: &str) -> Option<String> {
    let mut url = raw.trim().to_string();

    // SSH: git@github.com:user/repo.git → https://github.com/user/repo
    if url.starts_with("git@") {
        url = url.replacen("git@", "https://", 1);
        if let Some(pos) = url.find(':') {
            // Only replace the first colon after the host (not in https://)
            let after_scheme = &url["https://".len()..];
            if let Some(colon) = after_scheme.find(':') {
                let abs = "https://".len() + colon;
                url.replace_range(abs..abs + 1, "/");
            } else {
                url.replace_range(pos..pos + 1, "/");
            }
        }
    }

    // ssh://[user@]host[:port]/path → https://host/path
    // The SSH port is unrelated to the web port, so it must not leak into the URL.
    if let Some(rest) = url.strip_prefix("ssh://") {
        let (authority_with_user, path) = rest.split_once('/').unwrap_or((rest, ""));
        let authority = authority_with_user
            .rsplit_once('@')
            .map(|(_, host)| host)
            .unwrap_or(authority_with_user);
        let host = authority
            .split_once(':')
            .map(|(h, _)| h)
            .unwrap_or(authority);
        url = if path.is_empty() {
            format!("https://{host}")
        } else {
            format!("https://{host}/{path}")
        };
    }

    if url.ends_with(".git") {
        url.truncate(url.len() - 4);
    }

    if url.starts_with("https://") || url.starts_with("http://") {
        Some(strip_userinfo(&url))
    } else {
        None
    }
}

pub fn browser_url(repo: &Path) -> Option<String> {
    let raw = get_remote_url(repo)?;
    remote_to_browser_url(&raw)
}

pub fn detect_origin(repo: &Path) -> Option<RepoOrigin> {
    let url = get_remote_url(repo)?;
    let hostname = extract_hostname(&url)?;
    Some(classify_host(hostname))
}

/// Derive both the repository origin and the browser URL from a single remote
/// lookup, so `collect_project_log` never shells out to `git remote` twice.
fn resolve_remote(raw: Option<&str>) -> (Option<RepoOrigin>, Option<String>) {
    match raw {
        Some(url) => (
            extract_hostname(url).map(classify_host),
            remote_to_browser_url(url),
        ),
        None => (None, None),
    }
}

/// Build a browser URL for a branch, respecting platform-specific URL patterns.
pub fn branch_url(remote_url: &str, origin: Option<&RepoOrigin>, branch: &str) -> String {
    let encoded = urlencoded(branch);
    match origin {
        Some(RepoOrigin::GitLab | RepoOrigin::GitLabSelfHosted) => {
            format!("{remote_url}/-/tree/{encoded}")
        }
        Some(RepoOrigin::Bitbucket) => {
            format!("{remote_url}/branch/{encoded}")
        }
        _ => {
            // GitHub, Custom, and unknown all use /tree/
            format!("{remote_url}/tree/{encoded}")
        }
    }
}

/// Build a browser URL for a commit, respecting platform-specific URL patterns.
pub fn commit_url(remote_url: &str, origin: Option<&RepoOrigin>, hash: &str) -> String {
    match origin {
        Some(RepoOrigin::GitLab | RepoOrigin::GitLabSelfHosted) => {
            format!("{remote_url}/-/commit/{hash}")
        }
        Some(RepoOrigin::Bitbucket) => {
            format!("{remote_url}/commits/{hash}")
        }
        _ => {
            format!("{remote_url}/commit/{hash}")
        }
    }
}

/// Minimal percent-encoding for branch names in URLs (spaces, special chars).
fn urlencoded(s: &str) -> String {
    s.replace('%', "%25")
        .replace(' ', "%20")
        .replace('#', "%23")
        .replace('?', "%3F")
}

/// Build a project-level stat, counting each commit and each changed file once
/// even when several branches contain them.
fn project_diff_stat(branch_data: &[(BranchLog, HashSet<String>)]) -> DiffStat {
    let mut files: HashSet<&str> = HashSet::new();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut insertions = 0u32;
    let mut deletions = 0u32;
    for (branch, branch_files) in branch_data {
        if branch.diff_stat.is_none() {
            continue;
        }
        files.extend(branch_files.iter().map(String::as_str));
        for commit in &branch.commits {
            let Some(stat) = &commit.diff_stat else {
                continue;
            };
            if seen.insert(commit.hash.as_str()) {
                insertions += stat.insertions;
                deletions += stat.deletions;
            }
        }
    }
    DiffStat {
        files_changed: files.len() as u32,
        insertions,
        deletions,
    }
}

pub fn collect_project_log(
    repo: &Path,
    range: &TimeRange,
    author: Option<&str>,
    with_stat: bool,
) -> Option<ProjectLog> {
    let project_name = repo.file_name()?.to_string_lossy().to_string();
    let branches = list_branches(repo).ok()?;
    let (origin, remote) = resolve_remote(get_remote_url(repo).as_deref());

    // Collect per-branch logs in parallel: log_branch spawns one `git log`
    // process per branch and dominates the per-repo runtime.
    let branch_data: Vec<(BranchLog, HashSet<String>)> = branches
        .par_iter()
        .filter_map(|branch_name| {
            let (mut commits, branch_stat, branch_file_set) =
                log_branch(repo, branch_name, range, author, with_stat).ok()?;
            if commits.is_empty() {
                return None;
            }
            if let Some(base) = &remote {
                for c in &mut commits {
                    c.url = Some(commit_url(base, origin.as_ref(), &c.hash));
                }
            }
            let b_url = remote
                .as_deref()
                .map(|base| branch_url(base, origin.as_ref(), branch_name));
            Some((
                BranchLog {
                    name: branch_name.clone(),
                    url: b_url,
                    commits,
                    diff_stat: branch_stat,
                },
                branch_file_set,
            ))
        })
        .collect();

    if branch_data.is_empty() {
        return None;
    }

    let project_stat = if with_stat {
        Some(project_diff_stat(&branch_data))
    } else {
        None
    };

    let mut branch_logs: Vec<BranchLog> = branch_data.into_iter().map(|(b, _)| b).collect();

    branch_logs.sort_by(|a, b| {
        let a_primary = is_primary_branch(&a.name);
        let b_primary = is_primary_branch(&b.name);
        b_primary.cmp(&a_primary).then_with(|| a.name.cmp(&b.name))
    });

    Some(ProjectLog {
        project: project_name,
        path: repo.to_string_lossy().to_string(),
        origin,
        remote_url: remote,
        branches: branch_logs,
        diff_stat: project_stat,
    })
}

fn is_primary_branch(name: &str) -> bool {
    matches!(name, "main" | "master")
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    #[test]
    fn format_relative_just_now() {
        let now = Local::now();
        assert_eq!(format_relative(now, now), "just now");
    }

    #[test]
    fn format_relative_minutes() {
        let now = Local::now();
        let then = now - Duration::minutes(5);
        assert_eq!(format_relative(now, then), "5m ago");
    }

    #[test]
    fn format_relative_hours() {
        let now = Local::now();
        let then = now - Duration::hours(3);
        assert_eq!(format_relative(now, then), "3h ago");
    }

    #[test]
    fn format_relative_days() {
        let now = Local::now();
        let then = now - Duration::days(2);
        assert_eq!(format_relative(now, then), "2d ago");
    }

    #[test]
    fn detect_feat() {
        assert_eq!(
            detect_commit_type("feat: add spinner"),
            Some("feat".to_string())
        );
    }

    #[test]
    fn detect_fix() {
        assert_eq!(
            detect_commit_type("fix: off-by-one error"),
            Some("fix".to_string())
        );
    }

    #[test]
    fn detect_scoped() {
        assert_eq!(
            detect_commit_type("feat(auth): add OAuth"),
            Some("feat".to_string())
        );
    }

    #[test]
    fn detect_release() {
        assert_eq!(
            detect_commit_type("release: v1.0.0"),
            Some("release".to_string())
        );
    }

    #[test]
    fn detect_none_for_lone_hyphen() {
        assert_eq!(detect_commit_type("-: bad"), None);
    }

    #[test]
    fn detect_none_for_double_hyphen() {
        assert_eq!(detect_commit_type("feat--api: bad"), None);
    }

    #[test]
    fn detect_none_for_regular_message() {
        assert_eq!(detect_commit_type("Update README"), None);
    }

    #[test]
    fn detect_none_for_empty() {
        assert_eq!(detect_commit_type(""), None);
    }

    #[test]
    fn parse_commit_line_valid() {
        let now = Local::now();
        let time_str = now.to_rfc3339();
        let line = format!("abc1234\x00feat: add feature\x00{time_str}\x00{time_str}");
        let commit = parse_commit_line(&line, now);
        assert!(commit.is_some());
        let c = commit.unwrap_or_else(|| panic!("Expected Some"));
        assert_eq!(c.hash, "abc1234");
        assert_eq!(c.message, "feat: add feature");
        assert_eq!(c.commit_type, Some("feat".to_string()));
    }

    #[test]
    fn parse_commit_line_invalid() {
        let now = Local::now();
        assert!(parse_commit_line("incomplete line", now).is_none());
    }

    #[test]
    fn parse_commit_line_missing_committer_date_is_rejected() {
        let now = Local::now();
        let ts = now.to_rfc3339();
        let line = format!("abc1234\x00feat: add feature\x00{ts}");
        assert!(parse_commit_line(&line, now).is_none());
    }

    /// A rebased commit keeps its author date but gets a fresh committer date.
    /// Only the latter matches what `--after` selected on, so both have to
    /// survive parsing independently.
    #[test]
    fn parse_commit_line_keeps_author_and_committer_dates_apart() {
        let now = Local::now();
        let authored = now - Duration::days(16);
        let line = format!(
            "abc1234\x00feat: add feature\x00{}\x00{}",
            authored.to_rfc3339(),
            now.to_rfc3339()
        );

        let c = parse_commit_line(&line, now).unwrap_or_else(|| panic!("Expected Some"));

        assert_eq!(c.time, authored);
        assert_eq!(c.committer_time, now);
        assert_ne!(c.time, c.committer_time);
    }

    /// `relative_time` is derived from the author date, which is what the UI
    /// shows. Pinned here so the added committer date does not silently take
    /// over the display value.
    #[test]
    fn parse_commit_line_relative_time_follows_author_date() {
        let now = Local::now();
        let authored = now - Duration::days(16);
        let line = format!(
            "abc1234\x00feat: add feature\x00{}\x00{}",
            authored.to_rfc3339(),
            now.to_rfc3339()
        );

        let c = parse_commit_line(&line, now).unwrap_or_else(|| panic!("Expected Some"));

        assert_eq!(c.relative_time, format_relative(now, authored));
    }

    #[test]
    fn primary_branch_detected() {
        assert!(is_primary_branch("main"));
        assert!(is_primary_branch("master"));
        assert!(!is_primary_branch("feature/auth"));
        assert!(!is_primary_branch("develop"));
    }

    #[test]
    fn extract_hostname_https() {
        assert_eq!(
            extract_hostname("https://github.com/user/repo.git"),
            Some("github.com")
        );
        assert_eq!(
            extract_hostname("https://gitlab.com/group/project"),
            Some("gitlab.com")
        );
    }

    #[test]
    fn extract_hostname_http() {
        assert_eq!(
            extract_hostname("http://gitea.local/org/repo"),
            Some("gitea.local")
        );
    }

    #[test]
    fn extract_hostname_ssh_git_at() {
        assert_eq!(
            extract_hostname("git@github.com:user/repo.git"),
            Some("github.com")
        );
        assert_eq!(
            extract_hostname("git@gitlab.company.de:group/project.git"),
            Some("gitlab.company.de")
        );
    }

    #[test]
    fn extract_hostname_ssh_scheme() {
        assert_eq!(
            extract_hostname("ssh://git@bitbucket.org/team/repo.git"),
            Some("bitbucket.org")
        );
        assert_eq!(
            extract_hostname("ssh://git@gitlab.internal:2222/group/repo.git"),
            Some("gitlab.internal")
        );
    }

    #[test]
    fn extract_hostname_https_with_auth() {
        assert_eq!(
            extract_hostname("https://token@github.com/user/repo.git"),
            Some("github.com")
        );
    }

    #[test]
    fn extract_hostname_empty() {
        assert_eq!(extract_hostname(""), None);
        assert_eq!(extract_hostname("not-a-url"), None);
    }

    #[test]
    fn classify_github() {
        assert_eq!(classify_host("github.com"), RepoOrigin::GitHub);
        assert_eq!(classify_host("GitHub.com"), RepoOrigin::GitHub);
    }

    #[test]
    fn classify_gitlab() {
        assert_eq!(classify_host("gitlab.com"), RepoOrigin::GitLab);
    }

    #[test]
    fn classify_bitbucket() {
        assert_eq!(classify_host("bitbucket.org"), RepoOrigin::Bitbucket);
    }

    #[test]
    fn classify_gitlab_self_hosted() {
        assert_eq!(
            classify_host("gitlab.company.de"),
            RepoOrigin::GitLabSelfHosted
        );
        assert_eq!(
            classify_host("gitlab.internal"),
            RepoOrigin::GitLabSelfHosted
        );
    }

    #[test]
    fn classify_custom() {
        assert_eq!(
            classify_host("gitea.local"),
            RepoOrigin::Custom("gitea.local".to_string())
        );
        assert_eq!(
            classify_host("codeberg.org"),
            RepoOrigin::Custom("codeberg.org".to_string())
        );
    }

    #[test]
    fn branch_url_github() {
        let url = branch_url(
            "https://github.com/user/repo",
            Some(&RepoOrigin::GitHub),
            "main",
        );
        assert_eq!(url, "https://github.com/user/repo/tree/main");
    }

    #[test]
    fn branch_url_github_with_slash() {
        let url = branch_url(
            "https://github.com/user/repo",
            Some(&RepoOrigin::GitHub),
            "feature/auth",
        );
        assert_eq!(url, "https://github.com/user/repo/tree/feature/auth");
    }

    #[test]
    fn branch_url_gitlab() {
        let url = branch_url(
            "https://gitlab.com/group/project",
            Some(&RepoOrigin::GitLab),
            "develop",
        );
        assert_eq!(url, "https://gitlab.com/group/project/-/tree/develop");
    }

    #[test]
    fn branch_url_gitlab_self_hosted() {
        let url = branch_url(
            "https://gitlab.company.de/team/repo",
            Some(&RepoOrigin::GitLabSelfHosted),
            "main",
        );
        assert_eq!(url, "https://gitlab.company.de/team/repo/-/tree/main");
    }

    #[test]
    fn branch_url_bitbucket() {
        let url = branch_url(
            "https://bitbucket.org/team/repo",
            Some(&RepoOrigin::Bitbucket),
            "main",
        );
        assert_eq!(url, "https://bitbucket.org/team/repo/branch/main");
    }

    #[test]
    fn branch_url_no_origin_defaults_to_tree() {
        let url = branch_url("https://gitea.local/org/repo", None, "main");
        assert_eq!(url, "https://gitea.local/org/repo/tree/main");
    }

    #[test]
    fn commit_url_github() {
        let url = commit_url(
            "https://github.com/user/repo",
            Some(&RepoOrigin::GitHub),
            "abc1234",
        );
        assert_eq!(url, "https://github.com/user/repo/commit/abc1234");
    }

    #[test]
    fn commit_url_gitlab() {
        let url = commit_url(
            "https://gitlab.com/group/project",
            Some(&RepoOrigin::GitLab),
            "abc1234",
        );
        assert_eq!(url, "https://gitlab.com/group/project/-/commit/abc1234");
    }

    #[test]
    fn commit_url_bitbucket() {
        let url = commit_url(
            "https://bitbucket.org/team/repo",
            Some(&RepoOrigin::Bitbucket),
            "abc1234",
        );
        assert_eq!(url, "https://bitbucket.org/team/repo/commits/abc1234");
    }

    #[test]
    fn commit_url_no_origin_defaults_to_commit() {
        let url = commit_url("https://gitea.local/org/repo", None, "abc1234");
        assert_eq!(url, "https://gitea.local/org/repo/commit/abc1234");
    }

    #[test]
    fn urlencoded_special_chars() {
        assert_eq!(urlencoded("feature/auth"), "feature/auth");
        assert_eq!(urlencoded("my branch"), "my%20branch");
        assert_eq!(urlencoded("fix#123"), "fix%23123");
    }

    #[test]
    fn parse_numstat_line_normal() {
        let result = parse_numstat_line("3\t1\tsrc/foo.rs");
        assert_eq!(result, Some((3, 1, "src/foo.rs".to_string())));
    }

    #[test]
    fn parse_numstat_line_binary() {
        let result = parse_numstat_line("-\t-\timage.png");
        assert_eq!(result, Some((0, 0, "image.png".to_string())));
    }

    #[test]
    fn parse_numstat_line_invalid() {
        assert!(parse_numstat_line("not a numstat line").is_none());
        assert!(parse_numstat_line("").is_none());
    }

    #[test]
    fn parse_log_output_with_stat() {
        let now = Local::now();
        let ts = now.to_rfc3339();
        let input = format!(
            "abc1234\x00feat: add feature\x00{ts}\x00{ts}\n\
             3\t1\tsrc/main.rs\n\
             10\t0\tsrc/lib.rs\n\
             \n\
             def5678\x00fix: bug\x00{ts}\x00{ts}\n\
             2\t5\tsrc/main.rs\n"
        );
        let (commits, files) = parse_log_output(&input, now, true);
        assert_eq!(commits.len(), 2);

        let s0 = commits[0]
            .diff_stat
            .as_ref()
            .expect("commit 0 should have diff_stat");
        assert_eq!(s0.insertions, 13);
        assert_eq!(s0.deletions, 1);
        assert_eq!(s0.files_changed, 2);

        let s1 = commits[1]
            .diff_stat
            .as_ref()
            .expect("commit 1 should have diff_stat");
        assert_eq!(s1.insertions, 2);
        assert_eq!(s1.deletions, 5);
        assert_eq!(s1.files_changed, 1);

        // Branch-level dedup: src/main.rs + src/lib.rs = 2 unique files
        assert_eq!(files.len(), 2);
        assert!(files.contains("src/main.rs"));
        assert!(files.contains("src/lib.rs"));
    }

    #[test]
    fn parse_log_output_without_stat() {
        let now = Local::now();
        let ts = now.to_rfc3339();
        let input = format!("abc1234\x00feat: add feature\x00{ts}\x00{ts}\n");
        let (commits, files) = parse_log_output(&input, now, false);
        assert_eq!(commits.len(), 1);
        assert!(commits[0].diff_stat.is_none());
        assert!(files.is_empty());
    }

    fn commit_with_stat(hash: &str, ins: u32, del: u32) -> Commit {
        let now = Local::now();
        Commit {
            hash: hash.to_string(),
            message: "feat: x".to_string(),
            commit_type: Some("feat".to_string()),
            relative_time: String::new(),
            time: now,
            committer_time: now,
            url: None,
            diff_stat: Some(DiffStat {
                files_changed: 1,
                insertions: ins,
                deletions: del,
            }),
        }
    }

    fn branch_with_commits(commits: Vec<Commit>, files: &[&str]) -> (BranchLog, HashSet<String>) {
        let set: HashSet<String> = files.iter().map(|s| s.to_string()).collect();
        let branch = BranchLog {
            name: "b".to_string(),
            url: None,
            commits,
            diff_stat: Some(DiffStat {
                files_changed: files.len() as u32,
                insertions: 0,
                deletions: 0,
            }),
        };
        (branch, set)
    }

    #[test]
    fn project_diff_stat_dedupes_files_across_branches() {
        let data = vec![
            branch_with_commits(vec![commit_with_stat("a1", 10, 2)], &["a.rs", "b.rs"]),
            branch_with_commits(vec![commit_with_stat("b1", 5, 1)], &["b.rs", "c.rs"]),
        ];
        let stat = project_diff_stat(&data);
        assert_eq!(stat.insertions, 15);
        assert_eq!(stat.deletions, 3);
        // a.rs, b.rs, c.rs: b.rs counted once across branches.
        assert_eq!(stat.files_changed, 3);
    }

    #[test]
    fn project_diff_stat_counts_shared_commit_once() {
        let data = vec![
            branch_with_commits(
                vec![
                    commit_with_stat("shared", 10, 2),
                    commit_with_stat("only-a", 3, 0),
                ],
                &["a.rs"],
            ),
            branch_with_commits(vec![commit_with_stat("shared", 10, 2)], &["a.rs"]),
        ];
        let stat = project_diff_stat(&data);
        assert_eq!(stat.insertions, 13);
        assert_eq!(stat.deletions, 2);
    }

    #[test]
    fn project_diff_stat_ignores_branches_without_stat() {
        let mut data = vec![branch_with_commits(
            vec![commit_with_stat("x1", 4, 4)],
            &["x.rs"],
        )];
        let plain = BranchLog {
            name: "no-stat".to_string(),
            url: None,
            commits: vec![],
            diff_stat: None,
        };
        data.push((plain, HashSet::new()));
        let stat = project_diff_stat(&data);
        assert_eq!(stat.insertions, 4);
        assert_eq!(stat.deletions, 4);
        assert_eq!(stat.files_changed, 1);
    }

    #[test]
    fn sanitize_control_removes_escapes_keeps_text() {
        assert_eq!(sanitize_control("hi\x1b[31mx"), "hi[31mx");
        assert_eq!(sanitize_control("a\x07b\x00c"), "abc");
        // Printable unicode survives untouched.
        assert_eq!(sanitize_control("feat: café ✨"), "feat: café ✨");
    }

    #[test]
    fn parse_commit_line_sanitizes_message() {
        let now = Local::now();
        let ts = now.to_rfc3339();
        let line = format!("abc1234\x00feat: hi\x1b]0;pwn\x07\x00{ts}\x00{ts}");
        let commit = parse_commit_line(&line, now).expect("should parse");
        assert!(!commit.message.contains('\x1b'));
        assert!(!commit.message.contains('\x07'));
        assert_eq!(commit.commit_type.as_deref(), Some("feat"));
    }

    #[test]
    fn strip_userinfo_only_touches_authority() {
        assert_eq!(strip_userinfo("https://a:b@host/x@y"), "https://host/x@y");
        assert_eq!(strip_userinfo("https://host/path"), "https://host/path");
        // Non-http(s) inputs are returned unchanged.
        assert_eq!(strip_userinfo("git@github.com:o/r"), "git@github.com:o/r");
    }

    #[test]
    fn remote_to_browser_url_strips_https_credentials() {
        assert_eq!(
            remote_to_browser_url("https://user:token@github.com/o/r.git").as_deref(),
            Some("https://github.com/o/r")
        );
        assert_eq!(
            remote_to_browser_url("https://ghp_secret@gitlab.com/g/p.git").as_deref(),
            Some("https://gitlab.com/g/p")
        );
    }

    #[test]
    fn remote_to_browser_url_never_leaks_token() {
        let url = "https://ghp_secret@gitlab.com/g/p.git";
        let out = remote_to_browser_url(url).unwrap_or_default();
        assert!(!out.contains("ghp_secret"));
    }

    #[test]
    fn remote_to_browser_url_plain_urls_unchanged() {
        assert_eq!(
            remote_to_browser_url("https://github.com/o/r.git").as_deref(),
            Some("https://github.com/o/r")
        );
        assert_eq!(
            remote_to_browser_url("git@github.com:o/r.git").as_deref(),
            Some("https://github.com/o/r")
        );
    }

    #[test]
    fn remote_to_browser_url_drops_ssh_port() {
        assert_eq!(
            remote_to_browser_url("ssh://git@gitlab.internal:2222/group/repo.git").as_deref(),
            Some("https://gitlab.internal/group/repo")
        );
    }

    #[test]
    fn remote_to_browser_url_ssh_without_port() {
        assert_eq!(
            remote_to_browser_url("ssh://git@bitbucket.org/team/repo.git").as_deref(),
            Some("https://bitbucket.org/team/repo")
        );
    }

    #[test]
    fn remote_to_browser_url_scp_form_unchanged() {
        assert_eq!(
            remote_to_browser_url("git@github.com:user/repo.git").as_deref(),
            Some("https://github.com/user/repo")
        );
    }

    #[test]
    fn remote_to_browser_url_ssh_path_with_at_sign_unaffected() {
        assert_eq!(
            remote_to_browser_url("ssh://user@host/repo@special/thing.git").as_deref(),
            Some("https://host/repo@special/thing")
        );
    }

    #[test]
    fn build_log_args_places_branch_after_end_of_options() {
        let range = TimeRange {
            since: Local::now(),
            until: None,
        };
        let args = build_log_args(Path::new("/repo"), "main", &range, None, false);
        let sep = args
            .iter()
            .position(|a| a == "--end-of-options")
            .expect("separator present");
        assert_eq!(args.last().map(String::as_str), Some("main"));
        assert_eq!(args[sep + 1], "main");
    }

    #[test]
    fn build_log_args_treats_dash_ref_as_positional() {
        let range = TimeRange {
            since: Local::now(),
            until: None,
        };
        let malicious = "--output=/tmp/pwned";
        let args = build_log_args(Path::new("/repo"), malicious, &range, None, false);
        let sep = args
            .iter()
            .position(|a| a == "--end-of-options")
            .expect("separator present");
        // The crafted ref name only appears as the trailing positional, guarded
        // by the separator — never as a standalone leading flag.
        assert_eq!(args[sep + 1], malicious);
        assert_eq!(args.last().map(String::as_str), Some(malicious));
    }

    #[test]
    fn build_log_args_includes_author_until_and_numstat() {
        let range = TimeRange {
            since: Local::now(),
            until: Some(Local::now()),
        };
        let args = build_log_args(Path::new("/repo"), "dev", &range, Some("Jane"), true);
        assert!(args.iter().any(|a| a == "--numstat"));
        assert!(args.iter().any(|a| a == "--author=Jane"));
        assert!(args.iter().any(|a| a.starts_with("--before=")));
    }

    /// `--after`/`--before` select on the committer date, so that date has to
    /// be in the output for a consumer to be able to narrow the result further.
    #[test]
    fn build_log_args_requests_author_and_committer_dates() {
        let range = TimeRange {
            since: Local::now(),
            until: None,
        };
        let args = build_log_args(Path::new("/repo"), "main", &range, None, false);
        assert!(args.iter().any(|a| a == "--format=%h%x00%s%x00%aI%x00%cI"));
    }

    #[test]
    fn resolve_remote_derives_origin_and_url() {
        let (origin, url) = resolve_remote(Some("git@github.com:user/repo.git"));
        assert_eq!(origin, Some(RepoOrigin::GitHub));
        assert_eq!(url.as_deref(), Some("https://github.com/user/repo"));
    }

    #[test]
    fn resolve_remote_handles_missing_remote() {
        let (origin, url) = resolve_remote(None);
        assert!(origin.is_none());
        assert!(url.is_none());
    }
}
