//! Read only the root package in an operator-provisioned local mirror.
//! No checkout, user-provided revision, remote, filter or working tree.
use crate::{Error, ScopedTx};
use serde::Deserialize;
use skills::{MAX_BYTES, Package};
use std::{process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    source: String,
}

fn invalid() -> Error {
    Error::Skill(skills::Error::Reference)
}

async fn git(dir: &str, args: &[&str], limit: usize) -> Result<Vec<u8>, Error> {
    let mut command = Command::new("git")
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_NO_LAZY_FETCH", "1")
        .args(["--no-replace-objects", "--git-dir", dir])
        .args(args)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|_| Error::SourceUnavailable)?;
    let mut output = vec![];
    command
        .stdout
        .take()
        .ok_or(Error::SourceUnavailable)?
        .take(limit as u64 + 1)
        .read_to_end(&mut output)
        .await
        .map_err(|_| Error::SourceUnavailable)?;
    if output.len() > limit {
        return Err(invalid());
    }
    if !command
        .wait()
        .await
        .map_err(|_| Error::SourceUnavailable)?
        .success()
    {
        return Err(Error::SourceUnavailable);
    }
    Ok(output)
}

fn oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

async fn snapshot(dir: &str) -> Result<(String, Vec<u8>), Error> {
    let rev = git(dir, &["rev-parse", "--verify", "HEAD^{commit}"], 65).await?;
    let commit = std::str::from_utf8(&rev).map_err(|_| invalid())?.trim_end();
    if !oid(commit) {
        return Err(invalid());
    }
    // Resolve HEAD just once. Only accept a single, non-executable regular blob.
    let tree = git(
        dir,
        &["ls-tree", "-l", "-z", commit, "--", "skill.json"],
        256,
    )
    .await?;
    let entry = std::str::from_utf8(&tree)
        .map_err(|_| invalid())?
        .strip_suffix("\tskill.json\0")
        .ok_or_else(invalid)?;
    let mut fields = entry.split_ascii_whitespace();
    let (Some("100644"), Some("blob"), Some(blob), Some(size), None) = (
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
    ) else {
        return Err(invalid());
    };
    let size = size.parse::<usize>().map_err(|_| invalid())?;
    if !oid(blob) || size > MAX_BYTES {
        return Err(invalid());
    }
    let bytes = git(dir, &["cat-file", "blob", blob], size).await?;
    if bytes.len() != size {
        return Err(invalid());
    }
    Ok((commit.to_owned(), bytes))
}

impl ScopedTx {
    pub(super) async fn git_package(&mut self, input: &[u8]) -> Result<(String, Package), Error> {
        if input.len() > 512 || !input.trim_ascii_start().starts_with(b"{") {
            return Err(invalid());
        }
        let Request { source } = serde_json::from_slice(input).map_err(|_| invalid())?;
        if source.len() > 63
            || !source.starts_with(|c: char| c.is_ascii_lowercase())
            || !source
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(invalid());
        }
        let scope = &self.identity.scope;
        let dir: String = sqlx::query_scalar(
            "SELECT git_dir FROM irminsul.skill_git_sources WHERE tenant_id=$1 AND project_id=$2 AND alias=$3",
        ).bind(&scope.tenant).bind(&scope.project).bind(&source)
            .fetch_optional(&mut *self.tx).await?.ok_or(Error::NotFound)?;
        let (commit, bytes) = timeout(Duration::from_secs(5), snapshot(&dir))
            .await
            .map_err(|_| Error::SourceUnavailable)??;
        Ok((format!("git:{source}@{commit}"), Package::parse(&bytes)?))
    }
}
