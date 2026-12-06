//! Keeping the prompts and answers of the model calls that write digests.

use anyhow::{Context, Result};

pub(crate) fn trace_digest_attempt(
    label: &str,
    attempt: usize,
    suffix: &str,
    content: &str,
) -> Result<()> {
    let Some(dir) = std::env::var_os("DIGESTIVE_TRACE_DIR") else {
        return Ok(());
    };
    let dir = std::path::Path::new(&dir);
    std::fs::create_dir_all(dir).context("create daily digest trace directory")?;
    std::fs::write(dir.join(format!("{label}-{attempt}-{suffix}")), content)
        .context("write daily digest trace")
}
