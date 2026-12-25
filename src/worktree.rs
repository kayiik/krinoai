//! Git worktrees, so agents working in the same repository don't edit the same checkout.
use crate::util::*;
use std::path::{Path, PathBuf};

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = helper_command("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| bad(format!("git is not available: {e}")))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    } else {
        Err(bad(format!(
            "git {} failed: {}",
            args.first().copied().unwrap_or(""),
            first_line(&String::from_utf8_lossy(&out.stderr), 300)
        )))
    }
}

/// Approval always pins an immutable Git commit, never a user-supplied ref.
pub(crate) fn head_sha(dir: &Path) -> Result<String> {
    git(dir, &["--no-replace-objects", "rev-parse", "--verify", "HEAD^{commit}"])
}

/// True when the checkout at `dir` has no staged, unstaged or untracked
/// changes. Delivery approval pins a commit; a dirty tree means the
/// verifier/reviewer may have seen content that is not in that commit.
pub(crate) fn is_clean(dir: &Path) -> Result<bool> {
    Ok(git(
        dir,
        &["status", "--porcelain", "--untracked-files=all"],
    )?
    .is_empty())
}

/// A branch-safe slug: lowercase letters, digits and dashes.
pub fn slug(text: &str) -> String {
    let mut out = String::new();
    for c in text.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
        if out.len() >= 40 {
            break;
        }
    }
    out.trim_end_matches('-').to_owned()
}

fn valid_branch(b: &str) -> bool {
    !b.is_empty()
        && b.len() <= 120
        && !b.starts_with(['-', '/'])
        && !b.contains("..")
        && b.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.'))
}

/// Create (or reuse) the worktree for `branch` beside the repository that contains `folder`:
/// `<repo>.worktrees/<branch>`, like Copilot's own `/new worktree`. Returns its folder.
pub fn ensure(folder: &str, branch: &str) -> Result<String> {
    if !valid_branch(branch) {
        return Err(bad(format!("\"{branch}\" is not a usable branch name")));
    }
    let top = PathBuf::from(git(Path::new(folder), &["rev-parse", "--show-toplevel"])?);
    let name = top
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .ok_or_else(|| bad("Cannot name the repository folder"))?;
    let parent = top.parent().ok_or_else(|| bad("The repository has no parent folder"))?;
    let base = parent.join(format!("{name}.worktrees"));
    let plain = branch.replace('/', "-");
    // Distinct branches can sanitize to the same folder name ("a/b" and "a-b"): the folder must
    // actually be on `branch` to be reused, otherwise a hashed name is used.
    let candidates = [base.join(&plain), base.join(format!("{plain}-{}", &sha256_hex(branch)[..8]))];
    for dir in &candidates {
        if dir.join(".git").exists() {
            if git(dir, &["rev-parse", "--abbrev-ref", "HEAD"]).ok().as_deref() == Some(branch) {
                return Ok(dir.to_string_lossy().to_string());
            }
            continue;
        }
        std::fs::create_dir_all(&base)?;
        let target = dir.to_string_lossy().to_string();
        let exists = git(&top, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")]).is_ok();
        if exists {
            git(&top, &["worktree", "add", &target, branch])?;
        } else {
            git(&top, &["worktree", "add", "-b", branch, &target])?;
        }
        return Ok(target);
    }
    Err(bad(format!("The worktree folders for {branch} are used by other branches")))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn creates_and_reuses_a_worktree() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("app");
        std::fs::create_dir_all(&repo).unwrap();
        let run = |args: &[&str]| assert!(helper_command("git").arg("-C").arg(&repo).args(args).status().unwrap().success());
        run(&["init", "-q"]);
        run(&["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-q", "--allow-empty", "-m", "init"]);
        let wt = ensure(&repo.to_string_lossy(), "krino/t1-add-tests").unwrap();
        assert!(Path::new(&wt).join(".git").exists());
        assert!(wt.contains("app.worktrees"));
        assert_eq!(ensure(&repo.to_string_lossy(), "krino/t1-add-tests").unwrap(), wt);
        // A branch whose name sanitizes to the same folder gets its own folder.
        let other = ensure(&repo.to_string_lossy(), "krino-t1-add-tests").unwrap();
        assert_ne!(other, wt);
        assert!(ensure(&repo.to_string_lossy(), "../evil").is_err());
        assert_eq!(slug("Write README & tests!"), "write-readme-tests");
    }
}
