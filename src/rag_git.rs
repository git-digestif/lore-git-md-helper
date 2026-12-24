use std::collections::HashMap;

use anyhow::{Context, Result};

/// Describes a single path changed between two commits.
pub struct DiffEntry {
    pub path: String,
    /// New blob SHA (empty string of zeros for deletions).
    pub new_sha: String,
    /// True when the path was deleted.
    pub deleted: bool,
}

/// Whether `path` is an email of the corpus: `YYYY/MM/DD/HH-MM-SS.md`,
/// or `HH-MM-SS-N.md` when several emails share a timestamp.  The
/// summaries, threads and digests next to the emails carry further
/// suffixes such as `.ai.md` and have no Message-ID to cite.
fn is_email_path(path: &str) -> bool {
    let is_number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let Some(stem) = path.strip_suffix(".md") else {
        return false;
    };
    let parts: Vec<&str> = stem.split('/').collect();
    parts.len() == 4
        && parts[..3].iter().all(|s| is_number(s))
        && parts[3].split('-').all(is_number)
}

/// Diff two commits and return only changed emails (see
/// [`is_email_path`]).  Uses `git diff-tree -r` which is much faster than
/// a full `ls-tree` scan for incremental updates.
pub fn diff_tree(
    repo: &str,
    old: &str,
    new: &str,
    mut on_entry: impl FnMut(usize, &str),
) -> Result<Vec<DiffEntry>> {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;

    use crate::git_util::GitCommand;

    let mut child = GitCommand::new(repo, &["diff-tree", "-r", old, new])
        .stdout(Stdio::piped())
        .spawn()
        .context("git diff-tree failed")?;

    let stdout = child.take_stdout().context("no stdout from diff-tree")?;
    let reader = BufReader::new(stdout);

    let mut entries = Vec::new();
    for line in reader.lines() {
        let line = line.context("reading diff-tree output")?;
        // ":old_mode new_mode old_sha new_sha status\tpath"
        let Some((meta, path)) = line.split_once('\t') else {
            continue;
        };
        if !is_email_path(path) {
            continue;
        }
        let parts: Vec<&str> = meta.split_whitespace().collect();
        if parts.len() < 5 {
            continue;
        }
        let new_sha = parts[3].to_owned();
        let status = parts[4];
        let deleted = status == "D";
        entries.push(DiffEntry {
            path: path.to_owned(),
            new_sha,
            deleted,
        });
        on_entry(entries.len(), path);
    }

    child.wait_with_output()?;
    Ok(entries)
}

/// List all emails (see [`is_email_path`]) in the tree of `git_ref`.  Returns a map of `path -> blob SHA`.
///
/// Calls `on_entry(count, path)` for each entry so callers can display
/// scanning progress on large trees.  The entries stream directly from
/// a `git ls-tree -r` child process, so progress updates appear
/// continuously rather than only after the full output has been
/// buffered.
pub fn ls_tree(
    repo: &str,
    git_ref: &str,
    mut on_entry: impl FnMut(usize, &str),
) -> Result<HashMap<String, String>> {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;

    use crate::git_util::GitCommand;

    let mut child = GitCommand::new(repo, &["ls-tree", "-r", git_ref])
        .stdout(Stdio::piped())
        .spawn()
        .context(format!("git ls-tree {git_ref} failed"))?;

    let stdout = child.take_stdout().context("no stdout from ls-tree")?;
    let reader = BufReader::new(stdout);

    let mut map = HashMap::new();
    for line in reader.lines() {
        let line = line.context("reading ls-tree output")?;
        // "<mode> <type> <sha>\t<path>"
        let Some((meta, path)) = line.split_once('\t') else {
            continue;
        };
        if !is_email_path(path) {
            continue;
        }
        let sha = meta.split_whitespace().nth(2).unwrap_or("").to_owned();
        map.insert(path.to_owned(), sha);
        on_entry(map.len(), path);
    }

    child.wait_with_output()?;
    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fast_import::FastImport;
    use crate::git_util::tests::init_bare_repo;

    #[test]
    fn ls_tree_lists_only_emails() {
        let dir = init_bare_repo();
        let repo = dir.path().to_str().unwrap();

        let mut fi = FastImport::new(repo, "refs/heads/main").unwrap();
        fi.commit(
            "seed",
            &[
                ("2025/01/01/00-00-00.md", "email content"),
                ("2025/01/01/00-00-00-1.md", "same timestamp"),
                ("2025/01/01/00-00-00.thread.md", "thread content"),
                ("2025/01/01/00-00-00.ai.md", "summary"),
                ("2025/01/01/00-00-00.thread.human.md", "thread summary"),
                ("2025/01/01/digest.human.md", "daily digest"),
                ("2025/01/digest.monthly.ai.md", "monthly digest"),
                ("README.md", "not an email"),
            ],
        )
        .unwrap();
        fi.finish().unwrap();

        let tree = ls_tree(repo, "refs/heads/main", |_, _| {}).unwrap();

        let mut paths: Vec<&str> = tree.keys().map(String::as_str).collect();
        paths.sort();
        assert_eq!(
            paths,
            ["2025/01/01/00-00-00-1.md", "2025/01/01/00-00-00.md"]
        );
    }

    #[test]
    fn ls_tree_returns_blob_shas() {
        let dir = init_bare_repo();
        let repo = dir.path().to_str().unwrap();

        let mut fi = FastImport::new(repo, "refs/heads/main").unwrap();
        fi.commit("seed", &[("2025/01/01/00-00-00.md", "hello")])
            .unwrap();
        fi.finish().unwrap();

        let tree = ls_tree(repo, "refs/heads/main", |_, _| {}).unwrap();
        let sha = &tree["2025/01/01/00-00-00.md"];
        assert_eq!(sha.len(), 40, "should be a full hex SHA");
        assert!(sha.chars().all(|c| c.is_ascii_hexdigit()));
    }
}
