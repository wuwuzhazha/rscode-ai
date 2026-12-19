//! Git worktree isolation for agent tasks (OpenIDEA `worktree.rs`): a task can work in a new worktree on a branch
//! named `agent/<task>` under `<project>.worktrees`, leaving the user's checkout untouched.

use std::path::{Path, PathBuf};
use std::process::Command;

fn git(args: &[&str], cwd: &Path) -> Result<String, String> {
    let mut command = Command::new("git");
    command.args(args).current_dir(cwd);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let output = command.output().map_err(|error| format!("Could not run git: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        return Err(if stderr.is_empty() { stdout } else { stderr });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// What the New Agent Task "where it works" row knows about the project's Git repository.
#[derive(Clone, Debug, Default)]
pub struct RepoInfo {
    pub is_git: bool,
    pub current: Option<String>,
    pub branches: Vec<String>,
}

pub fn repo_info(root: &Path) -> RepoInfo {
    if !is_repo(root) {
        return RepoInfo::default();
    }
    let current = current_branch(root);
    let mut branches = branches(root);
    if let Some(current) = current.as_ref()
        && !branches.contains(current)
    {
        branches.insert(0, current.clone());
    }
    RepoInfo { is_git: true, current, branches }
}

pub fn is_repo(root: &Path) -> bool {
    git(&["rev-parse", "--is-inside-work-tree"], root).map(|value| value == "true").unwrap_or(false)
}

pub fn current_branch(root: &Path) -> Option<String> {
    git(&["rev-parse", "--abbrev-ref", "HEAD"], root).ok().filter(|branch| !branch.is_empty() && branch != "HEAD")
}

pub fn branches(root: &Path) -> Vec<String> {
    git(&["for-each-ref", "--format=%(refname:short)", "refs/heads"], root)
        .map(|output| output.lines().map(str::trim).filter(|line| !line.is_empty()).map(str::to_owned).collect())
        .unwrap_or_default()
}

/// The branch/directory slug of a task title: lowercase ASCII letters, digits and single hyphens, at most 28 characters.
pub fn slug(title: &str) -> String {
    let mut slug = String::new();
    let mut pending_hyphen = false;
    for ch in title.chars() {
        if ch.is_ascii_alphanumeric() {
            if pending_hyphen && !slug.is_empty() {
                slug.push('-');
            }
            pending_hyphen = false;
            slug.push(ch.to_ascii_lowercase());
            if slug.len() >= 28 {
                break;
            }
        } else {
            pending_hyphen = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() { "task".into() } else { slug }
}

/// Directory holding the project's task worktrees: `<parent>/<project>.worktrees`.
pub fn worktrees_dir(root: &Path) -> PathBuf {
    let name = root.file_name().and_then(|name| name.to_str()).unwrap_or("project");
    root.parent().unwrap_or(root).join(format!("{name}.worktrees"))
}

/// Creates a worktree for a new task on a fresh branch `agent/<slug>` from `base` (or the current branch).
/// Returns the worktree directory and the branch name.
pub fn create(root: &Path, title: &str, base: Option<&str>) -> Result<(PathBuf, String), String> {
    if !is_repo(root) {
        return Err("This folder is not a Git repository, so a worktree cannot be created. Use Local checkout instead.".into());
    }
    let base = base
        .map(str::trim)
        .filter(|base| !base.is_empty())
        .map(str::to_owned)
        .or_else(|| current_branch(root))
        .ok_or_else(|| "The repository has no checked-out branch. Pick a base branch for the worktree.".to_string())?;
    let target = worktrees_dir(root);
    std::fs::create_dir_all(&target).map_err(|error| format!("Could not create {}: {error}", target.display()))?;
    let slug = slug(title);
    let mut attempt = 1u32;
    let (dir, branch) = loop {
        let suffix = if attempt == 1 { String::new() } else { format!("-{attempt}") };
        let branch = format!("agent/{slug}{suffix}");
        let dir = target.join(format!("{slug}{suffix}"));
        let branch_exists = git(&["show-ref", "--verify", "--quiet", &format!("refs/heads/{branch}")], root).is_ok();
        if !dir.exists() && !branch_exists {
            break (dir, branch);
        }
        attempt += 1;
        if attempt > 100 {
            return Err("Could not find a free branch name for this task.".into());
        }
    };
    let dir_text = dir.to_string_lossy().to_string();
    git(&["worktree", "add", "-b", &branch, &dir_text, &base], root).map_err(|error| format!("Could not create worktree: {error}"))?;
    Ok((dir, branch))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_is_a_safe_branch_suffix() {
        assert_eq!(slug("Fix the login bug!"), "fix-the-login-bug");
        assert_eq!(slug("  Add   ACP   support  "), "add-acp-support");
        assert_eq!(slug(""), "task");
        assert_eq!(slug("!!!"), "task");
        assert!(slug(&"a".repeat(80)).len() <= 28);
        assert!(!slug("Überraschung").starts_with('-'));
    }

    #[test]
    fn worktrees_dir_sits_beside_the_project() {
        let dir = worktrees_dir(Path::new("/work/app"));
        assert_eq!(dir, PathBuf::from("/work/app.worktrees"));
    }
}