mod content_proof;
pub(crate) mod github;
pub(crate) mod gitlab;
pub(crate) mod http;
pub(crate) mod identity;
pub(crate) mod loading;
pub(crate) mod shared;
pub(crate) mod stream;
mod trees;
use crate::{
    provider_adapter, review_provider_for_host, BuiltDiff, ReviewProviderAdapter,
    ReviewProviderKind,
};
use anyhow::{anyhow, bail, Result};
use base64::Engine;
use oyo_core::git::FileStatus;
use oyo_core::multi::{ContentSource, FileEntry, PendingFileContent};
use oyo_core::MultiFileDiff;
use serde_json::Value;
use std::collections::HashSet;

#[derive(Debug, Clone)]
pub(crate) struct RemoteTarget {
    pub provider: ReviewProviderKind,
    pub host: String,
    pub repo: String,
    pub kind: RemoteTargetKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RemoteTargetKind {
    Review(u64),
    Commit(String),
    Compare {
        before: String,
        after: String,
        merge_base: bool,
    },
}

pub(crate) struct RemoteSnapshot {
    target: RemoteTarget,
    before_repo: String,
    after_repo: String,
    before: String,
    after: String,
    files: Vec<FileEntry>,
    review_version: Option<Value>,
}

impl RemoteSnapshot {
    pub(crate) fn matches_descriptor(&self, descriptor: &Value) -> bool {
        descriptor["target"].as_str() == Some(self.target.canonical_url().as_str())
            && descriptor["beforeRepository"].as_str() == Some(self.before_repo.as_str())
            && descriptor["afterRepository"].as_str() == Some(self.after_repo.as_str())
            && descriptor["beforeRevision"].as_str() == Some(self.before.as_str())
            && descriptor["afterRevision"].as_str() == Some(self.after.as_str())
            && descriptor.get("reviewVersion") == self.review_version.as_ref()
    }
}

fn split_remote_route<'a>(
    path: &'a str,
    marker: &str,
    provider: ReviewProviderKind,
) -> Option<(&'a str, &'a str)> {
    if matches!(provider, ReviewProviderKind::GitHub) {
        let repo_end = path.match_indices('/').nth(1)?.0;
        path[repo_end..]
            .strip_prefix(marker)
            .map(|target| (&path[..repo_end], target))
    } else {
        path.split_once(marker)
    }
}

fn validate_ref(value: &str) -> Result<()> {
    if value.is_empty()
        || value.contains("..")
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.~/".contains(&b))
    {
        bail!("Unsupported remote revision syntax");
    }
    Ok(())
}

fn github_revision_snapshot(
    adapter: &dyn ReviewProviderAdapter,
    target: &RemoteTarget,
) -> Result<RemoteSnapshot> {
    let endpoint = |revision: &str| format!("repos/{}/commits/{}", target.repo, encode(revision));
    let (before, after, files) = match &target.kind {
        RemoteTargetKind::Commit(reference) => {
            let commit = adapter.remote_json(&target.host, &endpoint(reference))?;
            let after = revision(&commit, "/sha")?;
            let parents = commit["parents"]
                .as_array()
                .ok_or_else(|| anyhow!("Missing commit parents"))?;
            let before = if let Some(parent) = parents.first() {
                revision(parent, "/sha")?
            } else {
                String::new()
            };
            let mut files = Vec::new();
            for page in 1..=31 {
                let response = adapter.remote_json(
                    &target.host,
                    &format!("{}?per_page=100&page={page}", endpoint(&after)),
                )?;
                let entries = response["files"]
                    .as_array()
                    .ok_or_else(|| anyhow!("Missing commit files"))?;
                if entries.is_empty() {
                    break;
                }
                files.extend(entries.iter().cloned());
                if files.len() >= 3000 {
                    bail!("GitHub commit file limit reached; refusing a potentially partial diff");
                }
            }
            (before, after, files)
        }
        RemoteTargetKind::Compare { before, after, .. } => {
            let base = revision(
                &adapter.remote_json(&target.host, &endpoint(before))?,
                "/sha",
            )?;
            let after = revision(
                &adapter.remote_json(&target.host, &endpoint(after))?,
                "/sha",
            )?;
            let comparison = adapter.remote_json(
                &target.host,
                &format!("repos/{}/compare/{base}...{after}", target.repo),
            )?;
            let before = revision(&comparison, "/merge_base_commit/sha")?;
            let files = comparison["files"]
                .as_array()
                .ok_or_else(|| anyhow!("Missing comparison files"))?
                .clone();
            if files.len() >= 300 {
                bail!("GitHub comparison file limit reached; refusing a potentially partial diff");
            }
            (before, after, files)
        }
        RemoteTargetKind::Review(_) => unreachable!(),
    };
    Ok(RemoteSnapshot {
        review_version: None,
        target: target.clone(),
        before_repo: target.repo.clone(),
        after_repo: target.repo.clone(),
        before,
        after,
        files: entries(files, false)?,
    })
}

fn field(value: &Value, pointer: &str) -> Result<String> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("Provider response missing {pointer}"))
}

fn revision(value: &Value, pointer: &str) -> Result<String> {
    let sha = field(value, pointer)?;
    if !matches!(sha.len(), 40 | 64) || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("Provider returned an invalid immutable revision");
    }
    Ok(sha)
}

pub(crate) fn encode(value: &str) -> String {
    value
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

impl RemoteTarget {
    pub(crate) fn canonical_url(&self) -> String {
        let marker = match self.provider {
            ReviewProviderKind::GitHub => "pull",
            ReviewProviderKind::GitLab => "-/merge_requests",
            ReviewProviderKind::Forgejo => "pulls",
        };
        let path = match &self.kind {
            RemoteTargetKind::Review(number) => format!("{marker}/{number}"),
            RemoteTargetKind::Commit(revision) => format!(
                "{}commit/{revision}",
                if matches!(self.provider, ReviewProviderKind::GitLab) {
                    "-/"
                } else {
                    ""
                }
            ),
            RemoteTargetKind::Compare {
                before,
                after,
                merge_base,
            } => format!(
                "{}compare/{before}{}{after}",
                if matches!(self.provider, ReviewProviderKind::GitLab) {
                    "-/"
                } else {
                    ""
                },
                if *merge_base { "..." } else { ".." }
            ),
        };
        format!("https://{}/{}/{path}", self.host, self.repo)
    }

    fn review_number(&self) -> Result<u64> {
        match self.kind {
            RemoteTargetKind::Review(number) => Ok(number),
            _ => bail!("Commit and comparison URLs are not supported by this provider adapter"),
        }
    }

    pub(crate) fn parse(url: &str) -> Result<Self> {
        Self::parse_with_provider(url, None)
    }

    pub(crate) fn parse_with_provider(
        url: &str,
        known_provider: Option<ReviewProviderKind>,
    ) -> Result<Self> {
        let url = url.split_once('#').map_or(url, |(url, _)| url);
        let (url, query) = url
            .split_once('?')
            .map_or((url, None), |(url, query)| (url, Some(query)));
        let rest = url
            .strip_prefix("https://")
            .ok_or_else(|| anyhow!("Remote URLs must use HTTPS"))?;
        let (host, path) = rest
            .split_once('/')
            .ok_or_else(|| anyhow!("Missing repository"))?;
        if host.is_empty()
            || !host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b))
        {
            bail!("Invalid remote host");
        }
        let host = host.to_ascii_lowercase();
        let provider = known_provider
            .or_else(|| crate::review_provider_for_configured_host(&host, false, false))
            .or_else(|| {
                if path.contains("/-/merge_requests/") {
                    Some(ReviewProviderKind::GitLab)
                } else if path.split('/').nth(2) == Some("pulls") {
                    Some(ReviewProviderKind::Forgejo)
                } else {
                    None
                }
            })
            .or_else(|| review_provider_for_host(&host))
            .ok_or_else(|| anyhow!("Unsupported or unauthenticated review provider: {host}"))?;
        let marker = match provider {
            ReviewProviderKind::GitHub => "/pull/",
            ReviewProviderKind::GitLab => "/-/merge_requests/",
            ReviewProviderKind::Forgejo => "/pulls/",
        };
        let review_route = split_remote_route(path, marker, provider);
        let (repo, kind) = if let Some((repo, number)) = review_route {
            let number = if matches!(provider, ReviewProviderKind::GitHub) {
                let route = number.strip_suffix('/').unwrap_or(number);
                let number = match route.split_once('/') {
                    Some((number, "changes" | "files" | "commits" | "checks")) => number,
                    None => route,
                    _ => bail!("Unsupported GitHub pull request subpage"),
                };
                if !number.bytes().all(|byte| byte.is_ascii_digit()) {
                    bail!("Expected a review number");
                }
                number
            } else {
                number.trim_end_matches('/')
            };
            let number = number
                .parse::<u64>()
                .ok()
                .filter(|n| *n > 0)
                .ok_or_else(|| anyhow!("Expected a review number without a subpage"))?;
            (repo, RemoteTargetKind::Review(number))
        } else {
            let path = path.trim_end_matches('/');
            let commit_marker = if matches!(provider, ReviewProviderKind::GitLab) {
                "/-/commit/"
            } else {
                "/commit/"
            };
            let compare_marker = if matches!(provider, ReviewProviderKind::GitLab) {
                "/-/compare/"
            } else {
                "/compare/"
            };
            if let Some((repo, revision)) = split_remote_route(path, commit_marker, provider) {
                validate_ref(revision)?;
                (repo, RemoteTargetKind::Commit(revision.to_owned()))
            } else if let Some((repo, range)) = split_remote_route(path, compare_marker, provider) {
                let (before, after, merge_base) =
                    if let Some((before, after)) = range.split_once("...") {
                        (before, after, true)
                    } else if let Some((before, after)) = range.split_once("..") {
                        if matches!(provider, ReviewProviderKind::GitHub) {
                            bail!("GitHub two-dot comparisons are unsupported");
                        }
                        (before, after, false)
                    } else {
                        bail!("Expected a two-dot or three-dot comparison");
                    };
                validate_ref(before)?;
                validate_ref(after)?;
                (
                    repo,
                    RemoteTargetKind::Compare {
                        before: before.to_owned(),
                        after: after.to_owned(),
                        merge_base,
                    },
                )
            } else {
                bail!("Unsupported remote target URL");
            }
        };
        if matches!(kind, RemoteTargetKind::Compare { .. }) && query.is_some() {
            bail!("Comparison URL query options are unsupported; use explicit two-dot or three-dot semantics");
        }
        if repo.split('/').count() < 2
            || repo.split('/').any(|part| {
                part.is_empty()
                    || part == "."
                    || part == ".."
                    || !part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            })
        {
            bail!("Invalid repository path");
        }
        Ok(Self {
            provider,
            host,
            repo: repo.to_owned(),
            kind,
        })
    }
}

fn pages(
    adapter: &dyn ReviewProviderAdapter,
    host: &str,
    endpoint: &str,
    expected: Option<u64>,
) -> Result<Vec<Value>> {
    collect_pages(expected, |page| {
        let separator = if endpoint.contains('?') { '&' } else { '?' };
        adapter.remote_json(
            host,
            &format!("{endpoint}{separator}per_page=100&limit=100&page={page}"),
        )
    })
}

fn collect_pages(
    expected: Option<u64>,
    mut fetch: impl FnMut(u32) -> Result<Value>,
) -> Result<Vec<Value>> {
    let mut all = Vec::new();
    if expected == Some(0) {
        return Ok(all);
    }
    for page in 1..=100 {
        let value = fetch(page)?;
        let items = value
            .as_array()
            .ok_or_else(|| anyhow!("Expected a provider file list"))?;
        if items.is_empty() {
            return Ok(all);
        }
        all.extend(items.iter().cloned());
        if let Some(expected) = expected {
            if all.len() as u64 > expected {
                bail!("Provider file list exceeded its changed-file count");
            }
            if all.len() as u64 == expected {
                return Ok(all);
            }
        }
    }
    bail!("Remote file enumeration exceeded its page limit; refusing a partial diff")
}

fn validate_path(path: &str) -> Result<()> {
    if path.is_empty()
        || path.starts_with('/')
        || path.contains('\\')
        || path.chars().any(char::is_control)
        || path
            .split('/')
            .any(|part| part.is_empty() || matches!(part, "." | ".."))
    {
        bail!("Provider returned an unsafe repository path");
    }
    Ok(())
}

fn entries(values: Vec<Value>, gitlab: bool) -> Result<Vec<FileEntry>> {
    let mut seen = HashSet::new();
    values
        .into_iter()
        .map(|value| {
            let path = field(&value, if gitlab { "/new_path" } else { "/filename" })?;
            validate_path(&path)?;
            if !seen.insert(path.clone()) {
                bail!("Provider repeated a changed file during pagination");
            }
            let status = if gitlab {
                if value["new_file"].as_bool() == Some(true) {
                    FileStatus::Added
                } else if value["deleted_file"].as_bool() == Some(true) {
                    FileStatus::Deleted
                } else if value["renamed_file"].as_bool() == Some(true) {
                    FileStatus::Renamed
                } else {
                    FileStatus::Modified
                }
            } else {
                match value["status"].as_str() {
                    Some("added") => FileStatus::Added,
                    Some("removed" | "deleted") => FileStatus::Deleted,
                    Some("renamed") => FileStatus::Renamed,
                    Some("modified" | "changed") => FileStatus::Modified,
                    other => bail!("Unsupported remote file status: {other:?}"),
                }
            };
            let old_path = if matches!(status, FileStatus::Renamed) {
                Some(
                    field(
                        &value,
                        if gitlab {
                            "/old_path"
                        } else {
                            "/previous_filename"
                        },
                    )?
                    .into(),
                )
            } else {
                None
            };
            if let Some(old_path) = &old_path {
                let old_path: &std::path::PathBuf = old_path;
                validate_path(&old_path.to_string_lossy())?;
            }
            Ok(FileEntry {
                path: path.clone().into(),
                display_name: path,
                old_path,
                old_source_path: None,
                new_source_path: None,
                status,
                insertions: value["additions"].as_u64().unwrap_or(0) as usize,
                deletions: value["deletions"].as_u64().unwrap_or(0) as usize,
                binary: false,
            })
        })
        .collect()
}

fn changed_file_count(metadata: &Value) -> Result<u64> {
    metadata["changed_files"]
        .as_u64()
        .ok_or_else(|| anyhow!("Provider did not report a complete changed-file count"))
}

fn verify_count(metadata: &Value, files: &[FileEntry]) -> Result<()> {
    let count = changed_file_count(metadata)?;
    if count != files.len() as u64 {
        bail!(
            "Provider file list is incomplete: expected {count}, received {}",
            files.len()
        );
    }
    Ok(())
}

pub(crate) fn github_snapshot(
    adapter: &dyn ReviewProviderAdapter,
    target: &RemoteTarget,
) -> Result<RemoteSnapshot> {
    if !matches!(target.kind, RemoteTargetKind::Review(_)) {
        return github_revision_snapshot(adapter, target);
    }
    let endpoint = format!("repos/{}/pulls/{}", target.repo, target.review_number()?);
    let pr = adapter.remote_json(&target.host, &endpoint)?;
    let head = revision(&pr, "/head/sha")?;
    let base = revision(&pr, "/base/sha")?;
    let expected = changed_file_count(&pr)?;
    let context = loading::current();
    let (comparison, files) = std::thread::scope(|scope| -> Result<_> {
        let files = scope.spawn(|| {
            context.run(|| {
                pages(
                    adapter,
                    &target.host,
                    &format!("{endpoint}/files"),
                    Some(expected),
                )
            })
        });
        let comparison = adapter.remote_json(
            &target.host,
            &format!("repos/{}/compare/{base}...{head}", target.repo),
        );
        let files = files
            .join()
            .map_err(|_| anyhow!("Remote file-list worker stopped"))?;
        Ok((comparison?, entries(files?, false)?))
    })?;
    let before = revision(&comparison, "/merge_base_commit/sha")?;
    verify_count(&pr, &files)?;
    let end = adapter.remote_json(&target.host, &endpoint)?;
    if end["head"]["sha"] != pr["head"]["sha"] || end["base"]["sha"] != pr["base"]["sha"] {
        bail!("Review changed while loading; retry to load a consistent snapshot");
    }
    Ok(RemoteSnapshot {
        review_version: Some(
            serde_json::json!({"baseTip": pr["base"]["sha"], "head": pr["head"]["sha"]}),
        ),
        target: RemoteTarget {
            repo: field(&pr, "/base/repo/full_name")?,
            ..target.clone()
        },
        before_repo: field(&pr, "/base/repo/full_name")?,
        after_repo: field(&pr, "/head/repo/full_name")?,
        before,
        after: head,
        files,
    })
}

pub(crate) fn gitlab_snapshot(
    adapter: &dyn ReviewProviderAdapter,
    target: &RemoteTarget,
) -> Result<RemoteSnapshot> {
    let project =
        adapter.remote_json(&target.host, &format!("projects/{}", encode(&target.repo)))?;
    let canonical_target = RemoteTarget {
        repo: field(&project, "/path_with_namespace")?,
        ..target.clone()
    };
    let target = &canonical_target;
    if !matches!(target.kind, RemoteTargetKind::Review(_)) {
        return trees::snapshot(adapter, target);
    }
    let endpoint = format!(
        "projects/{}/merge_requests/{}",
        encode(&target.repo),
        target.review_number()?
    );
    let pr = adapter.remote_json(&target.host, &endpoint)?;
    let before = revision(&pr, "/diff_refs/base_sha")?;
    let after = revision(&pr, "/diff_refs/head_sha")?;
    let files = entries(
        pages(adapter, &target.host, &format!("{endpoint}/diffs"), None)?,
        true,
    )?;
    let expected = pr["changes_count"]
        .as_str()
        .and_then(|s| s.parse::<usize>().ok())
        .ok_or_else(|| {
            anyhow!(
                "GitLab did not report an exact file count; refusing a potentially truncated diff"
            )
        })?;
    if files.len() != expected {
        bail!("GitLab returned an incomplete file list");
    }
    let end = adapter.remote_json(&target.host, &endpoint)?;
    if end["diff_refs"] != pr["diff_refs"] {
        bail!("Merge request changed while loading; retry");
    }
    let source = pr["source_project_id"]
        .as_u64()
        .ok_or_else(|| anyhow!("Missing source project"))?;
    let destination = pr["target_project_id"]
        .as_u64()
        .ok_or_else(|| anyhow!("Missing target project"))?;
    Ok(RemoteSnapshot {
        review_version: Some(pr["diff_refs"].clone()),
        target: target.clone(),
        before_repo: destination.to_string(),
        after_repo: source.to_string(),
        before,
        after,
        files,
    })
}

pub(crate) fn forgejo_snapshot(
    adapter: &dyn ReviewProviderAdapter,
    target: &RemoteTarget,
) -> Result<RemoteSnapshot> {
    if !matches!(target.kind, RemoteTargetKind::Review(_)) {
        return trees::snapshot(adapter, target);
    }
    let endpoint = format!("/repos/{}/pulls/{}", target.repo, target.review_number()?);
    let pr = adapter.remote_json(&target.host, &endpoint)?;
    let before = revision(&pr, "/merge_base")?;
    let after = revision(&pr, "/head/sha")?;
    let files = entries(
        pages(adapter, &target.host, &format!("{endpoint}/files"), None)?,
        false,
    )?;
    verify_count(&pr, &files)?;
    let end = adapter.remote_json(&target.host, &endpoint)?;
    if end["head"]["sha"] != pr["head"]["sha"] || end["base"]["sha"] != pr["base"]["sha"] {
        bail!("Pull request changed while loading; retry");
    }
    Ok(RemoteSnapshot {
        review_version: Some(
            serde_json::json!({"baseTip": pr["base"]["sha"], "head": pr["head"]["sha"]}),
        ),
        target: RemoteTarget {
            repo: field(&pr, "/base/repo/full_name")?,
            ..target.clone()
        },
        before_repo: field(&pr, "/base/repo/full_name")?,
        after_repo: field(&pr, "/head/repo/full_name")?,
        before,
        after,
        files,
    })
}

pub(crate) fn build(url: &str) -> Result<BuiltDiff> {
    stream::finish(url)
}

fn build_legacy(url: &str) -> Result<BuiltDiff> {
    let target = RemoteTarget::parse(url)?;
    let snapshot = provider_adapter(target.provider)?.remote_snapshot(&target)?;
    let target = snapshot.target.clone();
    let source = |repo: &str, revision: &str, path: &str| ContentSource::RemoteBlob {
        provider: snapshot.target.provider.id().to_owned(),
        host: snapshot.target.host.clone(),
        repo: repo.to_owned(),
        revision: revision.to_owned(),
        path: path.to_owned(),
    };
    let manifest = snapshot.files.iter().map(|file| serde_json::json!({"path": file.path, "oldPath": file.old_path, "status": format!("{:?}", file.status)})).collect::<Vec<_>>();
    let mut entries = Vec::new();
    for file in snapshot.files {
        let old = if snapshot.before.is_empty() || matches!(file.status, FileStatus::Added) {
            ContentSource::Empty
        } else {
            source(
                &snapshot.before_repo,
                &snapshot.before,
                &file
                    .old_path
                    .as_ref()
                    .unwrap_or(&file.path)
                    .to_string_lossy(),
            )
        };
        let new = if matches!(file.status, FileStatus::Deleted) {
            ContentSource::Empty
        } else {
            source(
                &snapshot.after_repo,
                &snapshot.after,
                &file.path.to_string_lossy(),
            )
        };
        entries.push((file, old, new));
    }
    let mut multi_diff = MultiFileDiff::from_pending_files(None, entries, false);
    multi_diff.remote_snapshot = Some(serde_json::json!({
        "version": 1, "target": target.canonical_url(), "provider": target.provider.id(), "host": target.host,
        "beforeRepository": snapshot.before_repo, "afterRepository": snapshot.after_repo,
        "beforeRevision": snapshot.before, "afterRevision": snapshot.after, "files": manifest,
        "reviewVersion": snapshot.review_version,
    }));
    let remote_validation = multi_diff
        .remote_snapshot
        .clone()
        .map(stream::ValidatedSnapshot::legacy);
    Ok(BuiltDiff {
        remote_validation,
        multi_diff,
        branch: Some(url.to_owned()),
        workspace_root: None,
    })
}

fn git_blob(
    kind: ReviewProviderKind,
    host: &str,
    repo: &str,
    commit: &str,
    path: &str,
) -> Result<Value> {
    let adapter = provider_adapter(kind)?;
    let prefix = if matches!(kind, ReviewProviderKind::Forgejo) {
        "/"
    } else {
        ""
    };
    let mut tree = commit.to_owned();
    let components = path.split('/').collect::<Vec<_>>();
    for (index, component) in components.iter().enumerate() {
        let mut found = None;
        for page in 1..=1000 {
            let endpoint =
                format!("{prefix}repos/{repo}/git/trees/{tree}?per_page=100&page={page}");
            let owned_host = host.to_owned();
            let value = loading::tree_page(format!("{kind:?}:{host}:{endpoint}"), move || {
                provider_adapter(kind)?.remote_json(&owned_host, &endpoint)
            })?;
            if matches!(kind, ReviewProviderKind::GitHub)
                && value["truncated"].as_bool() == Some(true)
            {
                bail!("Provider truncated the repository tree");
            }
            let entries = value["tree"]
                .as_array()
                .ok_or_else(|| anyhow!("Missing repository tree"))?;
            if let Some(entry) = entries
                .iter()
                .find(|entry| entry["path"].as_str() == Some(component))
            {
                found = Some(entry.clone());
                break;
            }
            if matches!(kind, ReviewProviderKind::GitHub)
                || value["truncated"].as_bool() == Some(false)
                || entries.is_empty()
            {
                break;
            }
        }
        let entry = found.as_ref().ok_or_else(|| anyhow!("File is absent from its immutable repository tree or the tree exceeded the page limit"))?;
        let sha = revision(entry, "/sha")?;
        if index + 1 == components.len() {
            if entry["type"].as_str() != Some("blob") {
                bail!("Remote submodules are unsupported");
            }
            if entry["size"]
                .as_u64()
                .is_some_and(|size| size > 32 * 1024 * 1024)
            {
                return Err(shared::ReadFailure {
                    kind: shared::FailureKind::TooLarge,
                    message: "File exceeds the 32 MiB loading limit".into(),
                }
                .into());
            }
            let value =
                adapter.remote_json(host, &format!("{prefix}repos/{repo}/git/blobs/{sha}"))?;
            if value["sha"].as_str() != Some(sha.as_str()) {
                bail!("Provider changed the requested immutable blob identity");
            }
            return Ok(value);
        }
        if entry["type"].as_str() != Some("tree") {
            bail!("Remote path traverses a non-directory object");
        }
        tree = sha;
    }
    bail!("Empty repository path")
}

fn load_uncached(source: &ContentSource) -> Result<Vec<u8>> {
    let ContentSource::RemoteBlob {
        provider,
        host,
        repo,
        revision,
        path,
    } = source
    else {
        return if matches!(source, ContentSource::Empty) {
            Ok(Vec::new())
        } else {
            Err(anyhow!("Invalid remote content source"))
        };
    };
    let kind = match provider.as_str() {
        "github" => ReviewProviderKind::GitHub,
        "gitlab" => ReviewProviderKind::GitLab,
        "forgejo" => ReviewProviderKind::Forgejo,
        _ => bail!("Unknown remote provider"),
    };
    if kind != ReviewProviderKind::GitHub {
        let request = match kind {
            ReviewProviderKind::GitLab => gitlab::request(
                host,
                &format!(
                    "projects/{}/repository/files/{}/raw?ref={revision}",
                    encode(repo),
                    encode(path)
                ),
                "Accept: application/octet-stream",
            ),
            ReviewProviderKind::Forgejo => crate::forgejo::read_request(
                host,
                &format!(
                    "/repos/{}/raw/{}?ref={revision}",
                    repo.split('/').map(encode).collect::<Vec<_>>().join("/"),
                    path.split('/').map(encode).collect::<Vec<_>>().join("/")
                ),
                "Accept: application/octet-stream",
            )?,
            ReviewProviderKind::GitHub => unreachable!(),
        };
        let bytes = request.execute()?.body;
        if bytes.len() > 32 * 1024 * 1024 {
            return Err(shared::ReadFailure {
                kind: shared::FailureKind::TooLarge,
                message: "File exceeds the 32 MiB loading limit".into(),
            }
            .into());
        }
        return Ok(bytes);
    }
    let value = git_blob(kind, host, repo, revision, path)?;
    let size = value["size"]
        .as_u64()
        .ok_or_else(|| anyhow!("Missing remote file size"))?;
    if size > 32 * 1024 * 1024 {
        return Err(shared::ReadFailure {
            kind: shared::FailureKind::TooLarge,
            message: "File exceeds the 32 MiB loading limit".into(),
        }
        .into());
    }
    if value["type"]
        .as_str()
        .is_some_and(|kind| !matches!(kind, "file" | "blob"))
    {
        bail!("Remote file type is unsupported");
    }
    if value["encoding"].as_str() != Some("base64") {
        bail!("Provider did not supply full base64 file contents");
    }
    let content = value["content"]
        .as_str()
        .ok_or_else(|| anyhow!("Missing remote file contents"))?;
    let decoded = base64::engine::general_purpose::STANDARD.decode(
        content
            .bytes()
            .filter(|b| !b.is_ascii_whitespace())
            .collect::<Vec<_>>(),
    )?;
    if decoded.len() as u64 != size {
        bail!("Incomplete remote file contents");
    }
    oyo_core::patch::BlobId::parse(&field(&value, "/sha")?)
        .and_then(|id| id.verify(&decoded))
        .map_err(|error| anyhow!(error.to_string()))?;
    Ok(decoded)
}

type BlobCache = std::collections::VecDeque<(ContentSource, Vec<u8>)>;
static BLOB_CACHE: std::sync::Mutex<BlobCache> =
    std::sync::Mutex::new(std::collections::VecDeque::new());

fn cached_content(source: &ContentSource) -> Option<Vec<u8>> {
    BLOB_CACHE
        .lock()
        .ok()?
        .iter()
        .find(|(key, _)| key == source)
        .map(|(_, bytes)| bytes.clone())
}

fn cache_content(source: ContentSource, bytes: Vec<u8>) {
    if let Ok(mut cache) = BLOB_CACHE.lock() {
        cache.retain(|(key, _)| key != &source);
        while cache.len() >= 1024
            || cache.iter().map(|(_, bytes)| bytes.len()).sum::<usize>() + bytes.len()
                > 64 * 1024 * 1024
        {
            if cache.pop_front().is_none() {
                break;
            }
        }
        cache.push_back((source, bytes));
    }
}

fn load(source: &ContentSource) -> Result<Vec<u8>> {
    if let Some(bytes) = cached_content(source) {
        return Ok(bytes);
    }
    let owned = source.clone();
    let bytes = loading::current()
        .source(source.clone(), None, move || load_uncached(&owned))?
        .as_ref()
        .clone();
    if !matches!(source,ContentSource::RemoteBlob {provider,..} if provider!="github") {
        cache_content(source.clone(), bytes.clone());
    }
    Ok(bytes)
}

fn combine_content_sides(old: Result<Vec<u8>>, new: Result<Vec<u8>>) -> Result<(Vec<u8>, Vec<u8>)> {
    match (old, new) {
        (Ok(old), Ok(new)) => Ok((old, new)),
        (Err(old), Err(new)) => {
            use shared::{FailureKind, ReadFailure};
            let rank = |kind| match kind {
                FailureKind::Blocked => 4,
                FailureKind::Other => 3,
                FailureKind::Missing | FailureKind::TooLarge => 2,
                FailureKind::Cancelled => 1,
            };
            let old = ReadFailure::from_error(old);
            let new = ReadFailure::from_error(new);
            Err(if rank(new.kind) > rank(old.kind) {
                new
            } else {
                old
            }
            .into())
        }
        (Err(error), _) | (_, Err(error)) => Err(error),
    }
}

pub(crate) fn load_pair(request: &PendingFileContent) -> Result<(Vec<u8>, Vec<u8>)> {
    if matches!(request.old, ContentSource::Empty) || matches!(request.new, ContentSource::Empty) {
        return Ok((load(&request.old)?, load(&request.new)?));
    }
    if request.old == request.new {
        let bytes = load(&request.old)?;
        return Ok((bytes.clone(), bytes));
    }
    let context = loading::current();
    std::thread::scope(|scope| {
        let old = scope.spawn(|| context.run(|| load(&request.old)));
        let new = load(&request.new);
        let old = old
            .join()
            .map_err(|_| anyhow!("Remote content worker stopped"))?;
        combine_content_sides(old, new)
    })
}

pub(crate) fn run_command(command: std::process::Command, input: Option<&str>) -> Result<String> {
    run_command_response(command, input, http::ResponseFormat::Body)
}

pub(super) fn run_public_http(
    command: std::process::Command,
    provider: ReviewProviderKind,
) -> Result<String> {
    run_command_response(command, None, http::ResponseFormat::Headers(provider))
}

fn run_command_response(
    command: std::process::Command,
    input: Option<&str>,
    response_format: http::ResponseFormat,
) -> Result<String> {
    Ok(String::from_utf8(
        run_response(command, input, response_format)?.body,
    )?)
}

fn run_response(
    mut command: std::process::Command,
    input: Option<&str>,
    response_format: http::ResponseFormat,
) -> Result<http::Response> {
    use std::io::{Read, Write};
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    const LIMIT: u64 = 48 * 1024 * 1024;
    // A trace prints the comment, whose text could read as the provider's answer.
    for name in ["GH_DEBUG", "GLAB_DEBUG", "GLAB_DEBUG_HTTP", "DEBUG"] {
        command.env_remove(name);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    if loading::cancelled() {
        return Err(shared::ReadFailure::cancelled().into());
    }
    if input.is_some_and(|input| input.len() > 65536) {
        bail!("Private transport configuration exceeds its loading limit");
    }
    let _permit = loading::TransportPermit::acquire()?;
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = loading::RegisteredChild::spawn(&mut command)?;
    if let Some(input) = input {
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(input.as_bytes())?;
        }
    }
    drop(child.stdin.take());
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("Missing transport output"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow!("Missing transport diagnostics"))?;
    let output_reader = std::thread::spawn(move || {
        let mut reader = http::ResponseBody::new(std::io::BufReader::new(stdout), response_format);
        let mut bytes = Vec::new();
        reader.by_ref().take(LIMIT + 1).read_to_end(&mut bytes)?;
        Ok::<_, std::io::Error>(http::Response {
            body: bytes,
            headers: reader.take_headers(),
        })
    });
    let error_reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        stderr.take(65537).read_to_end(&mut bytes).map(|_| bytes)
    });
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut status = None;
    let mut output_reader = Some(output_reader);
    let mut output = None;
    loop {
        if output_reader
            .as_ref()
            .is_some_and(|reader| reader.is_finished())
        {
            output = Some(
                output_reader
                    .take()
                    .unwrap()
                    .join()
                    .map_err(|_| anyhow!("Transport reader failed"))?,
            );
            if output.as_ref().is_some_and(|v| {
                v.as_ref()
                    .map_or(true, |response| response.body.len() as u64 > LIMIT)
            }) {
                child.stop();
            }
        }
        if status.is_none() {
            status = child.try_wait()?;
        }
        if status.is_some() && output.is_some() && error_reader.is_finished() {
            break;
        }
        if Instant::now() >= deadline || loading::cancelled() {
            child.stop();
            if loading::cancelled() {
                return Err(shared::ReadFailure::cancelled().into());
            }
            bail!("Remote request timed out after 30 seconds");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let response = output.ok_or_else(|| anyhow!("Transport reader stopped"))??;
    let bytes = &response.body;
    let errors = error_reader
        .join()
        .map_err(|_| anyhow!("Transport diagnostics failed"))??;
    if bytes.len() as u64 > LIMIT {
        bail!("Remote response exceeds the 48 MiB transport limit");
    }
    let status = status.ok_or_else(|| anyhow!("Remote request timed out after 30 seconds"))?;
    if !status.success() {
        return Err(shared::ReadFailure {
            kind: shared::FailureKind::Blocked,
            message: format!(
                "Remote request failed: {}",
                oyo_core::patch::terminal_text(String::from_utf8_lossy(&errors).trim())
            ),
        }
        .into());
    }
    Ok(response)
}

pub(crate) fn same_review_snapshot(left: &serde_json::Value, right: &serde_json::Value) -> bool {
    if left == right {
        return left["acquisition"] != "patch-v1" || left["streamState"] == "complete";
    }
    let normalize = |value: &serde_json::Value| -> Option<serde_json::Value> {
        if value["version"] != 1
            || value["reviewVersion"].is_null()
            || value["acquisition"] == "patch-v1" && value["streamState"] != "complete"
        {
            return None;
        }
        let mut value = value.clone();
        let object = value.as_object_mut()?;
        for key in [
            "acquisition",
            "coverage",
            "streamState",
            "expectedFiles",
            "expectedAdditions",
            "expectedDeletions",
        ] {
            object.remove(key);
        }
        for key in [
            "beforeRepositoryId",
            "afterRepositoryId",
            "sourceRepositoryPath",
            "sourceBranch",
            "targetBranch",
        ] {
            if left.get(key).is_none() || right.get(key).is_none() {
                object.remove(key);
            }
        }
        let files = object.get_mut("files")?.as_array_mut()?;
        files.sort_by_cached_key(serde_json::Value::to_string);
        Some(value)
    };
    match (normalize(left), normalize(right)) {
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn completed_patch_preserves_legacy_review_identity_without_ignoring_changes() {
        let legacy = json!({"version":1,"provider":"github","target":"https://github.com/o/r/pull/1","host":"github.com","beforeRepository":"o/r","afterRepository":"fork/r","beforeRevision":"old","afterRevision":"new","reviewVersion":{"baseTip":"tip","head":"new"},"files":[{"path":"b","oldPath":null,"status":"Added"},{"path":"a","oldPath":null,"status":"Modified"}]});
        let mut patch = legacy.clone();
        patch["acquisition"] = "patch-v1".into();
        patch["streamState"] = "complete".into();
        patch["expectedFiles"] = 2.into();
        patch["expectedAdditions"] = 4.into();
        patch["expectedDeletions"] = 1.into();
        patch["beforeRepositoryId"] = 1.into();
        patch["afterRepositoryId"] = 2.into();
        patch["sourceRepositoryPath"] = "fork/r".into();
        patch["sourceBranch"] = "topic".into();
        patch["targetBranch"] = "main".into();
        patch["files"].as_array_mut().unwrap().reverse();
        assert!(same_review_snapshot(&legacy, &patch));
        for (key, value) in [
            ("afterRevision", json!("changed")),
            ("beforeRepository", json!("other/r")),
            ("streamState", json!("receiving")),
            ("files", json!([])),
        ] {
            let mut changed = patch.clone();
            changed[key] = value;
            assert!(!same_review_snapshot(&legacy, &changed));
        }
        let mut changed = patch.clone();
        changed["beforeRepositoryId"] = 99.into();
        assert!(!same_review_snapshot(&patch, &changed));
        for key in ["sourceRepositoryPath", "sourceBranch", "targetBranch"] {
            let mut changed = patch.clone();
            changed[key] = "other".into();
            assert!(!same_review_snapshot(&patch, &changed));
        }
    }

    #[test]
    fn github_review_subpages_preserve_the_review_identity() {
        let base = RemoteTarget::parse("https://github.com/ahkohd/oyo/pull/170").unwrap();
        for suffix in [
            "",
            "/",
            "/changes",
            "/files",
            "/commits",
            "/checks",
            "/changes/",
        ] {
            for decoration in ["", "?diff=split#diff-123", "#anchor?part=2"] {
                let url = format!("https://github.com/ahkohd/oyo/pull/170{suffix}{decoration}");
                let target =
                    RemoteTarget::parse(&url).unwrap_or_else(|error| panic!("{url}: {error}"));
                assert_eq!(target.canonical_url(), base.canonical_url());
                assert_eq!(target.provider, base.provider);
                assert_eq!(target.host, base.host);
                assert_eq!(target.repo, base.repo);
                assert_eq!(target.kind, base.kind);
            }
        }
        let named_pull = RemoteTarget::parse("https://github.com/o/pull/pull/170/changes").unwrap();
        assert_eq!(named_pull.repo, "o/pull");
        assert_eq!(named_pull.kind, RemoteTargetKind::Review(170));
        let enterprise = RemoteTarget::parse_with_provider(
            "https://github.example.com/o/r/pull/170/files",
            Some(ReviewProviderKind::GitHub),
        )
        .unwrap();
        assert_eq!(
            enterprise.canonical_url(),
            "https://github.example.com/o/r/pull/170"
        );
    }

    #[test]
    fn github_review_subpages_reject_malformed_or_unrecognized_routes() {
        for tail in [
            "170/unknown",
            "170/changes/extra",
            "170/files/extra",
            "170//changes",
            "170/changes//",
            "170//",
            "+170/changes",
            "0/changes",
            "-1/files",
            "18446744073709551616/checks",
            "170%2Fchanges",
            "170/files%2Fextra",
        ] {
            let url = format!("https://github.com/ahkohd/oyo/pull/{tail}");
            assert!(RemoteTarget::parse(&url).is_err(), "{url}");
        }
        assert!(RemoteTarget::parse("https://github.com/o/r/nested/pull/170/changes").is_err());
        for url in [
            "https://github.com/o/r/pull/170/commit/topic/pull/171/files",
            "https://github.com/o/r/pull/170/compare/base...head",
            "https://github.com/o/r/pull/170/commit/topic",
        ] {
            assert!(RemoteTarget::parse(url).is_err(), "{url}");
        }

        for (url, provider) in [
            (
                "https://gitlab.com/g/r/-/merge_requests/170/files",
                ReviewProviderKind::GitLab,
            ),
            (
                "https://codeberg.org/o/r/pulls/170/changes",
                ReviewProviderKind::Forgejo,
            ),
        ] {
            assert!(RemoteTarget::parse_with_provider(url, Some(provider)).is_err());
        }
    }

    #[test]
    fn review_subpage_normalization_does_not_rewrite_revision_paths() {
        let commit =
            RemoteTarget::parse("https://github.com/o/r/commit/topic/changes?view=split#L1")
                .unwrap();
        assert_eq!(
            commit.kind,
            RemoteTargetKind::Commit("topic/changes".to_owned())
        );
        let comparison =
            RemoteTarget::parse("https://github.com/o/r/compare/base...topic/files#anchor?part=2")
                .unwrap();
        assert_eq!(
            comparison.kind,
            RemoteTargetKind::Compare {
                before: "base".to_owned(),
                after: "topic/files".to_owned(),
                merge_base: true
            }
        );
        let commit =
            RemoteTarget::parse("https://github.com/o/r/commit/topic/pull/170/changes").unwrap();
        assert_eq!(commit.repo, "o/r");
        assert_eq!(
            commit.kind,
            RemoteTargetKind::Commit("topic/pull/170/changes".to_owned())
        );
        let comparison =
            RemoteTarget::parse("https://github.com/o/r/compare/base...topic/pull/170/files")
                .unwrap();
        assert_eq!(comparison.repo, "o/r");
        assert_eq!(
            comparison.kind,
            RemoteTargetKind::Compare {
                before: "base".to_owned(),
                after: "topic/pull/170/files".to_owned(),
                merge_base: true
            }
        );
        let comparison =
            RemoteTarget::parse("https://github.com/o/r/compare/base...topic/commit/ref").unwrap();
        assert_eq!(comparison.repo, "o/r");
        assert_eq!(
            comparison.kind,
            RemoteTargetKind::Compare {
                before: "base".to_owned(),
                after: "topic/commit/ref".to_owned(),
                merge_base: true
            }
        );
        for repo in ["o/pull", "o/commit", "o/compare"] {
            let commit =
                RemoteTarget::parse(&format!("https://github.com/{repo}/commit/ref")).unwrap();
            assert_eq!(commit.repo, repo);
            assert_eq!(commit.kind, RemoteTargetKind::Commit("ref".to_owned()));
        }
        assert!(RemoteTarget::parse(
            "https://github.com/o/r/compare/base...topic/pull/170/files?expand=1"
        )
        .is_err());
        assert!(
            RemoteTarget::parse("https://github.com/o/r/compare/base...head?expand=1#anchor")
                .is_err()
        );
    }

    #[test]
    fn urls_preserve_provider_host_and_nested_repository() {
        let target =
            RemoteTarget::parse("https://gitlab.com/group/sub/project/-/merge_requests/7").unwrap();
        assert_eq!(target.repo, "group/sub/project");
        assert_eq!(target.kind, RemoteTargetKind::Review(7));
        assert_eq!(
            RemoteTarget::parse("https://codeberg.org/owner/repo/pulls/12")
                .unwrap()
                .host,
            "codeberg.org"
        );
        assert!(RemoteTarget::parse("https://github.com/owner/repo/compare/a..b").is_err());
        assert!(RemoteTarget::parse("https://user@github.com/owner/repo/pull/1").is_err());
        assert!(RemoteTarget::parse("https://github.com/owner/../pull/1").is_err());
    }

    #[test]
    fn rename_paths_and_absent_sides_are_distinct() {
        let files = entries(
            vec![
                json!({"filename":"new.rs","previous_filename":"old.rs","status":"renamed"}),
                json!({"filename":"added.rs","status":"added"}),
                json!({"filename":"deleted.rs","status":"removed"}),
            ],
            false,
        )
        .unwrap();
        assert_eq!(
            files[0].old_path.as_deref(),
            Some(std::path::Path::new("old.rs"))
        );
        assert!(matches!(files[1].status, FileStatus::Added));
        assert!(matches!(files[2].status, FileStatus::Deleted));
    }

    #[test]
    fn incomplete_and_duplicate_files_are_rejected() {
        let file = json!({"filename":"file.rs","status":"modified"});
        assert!(entries(vec![file.clone(), file.clone()], false).is_err());
        let files = entries(vec![file], false).unwrap();
        assert!(verify_count(&json!({"changed_files": 2}), &files).is_err());
        assert!(entries(vec![json!({"new_path":"file.rs","too_large":true})], true).is_ok());
    }

    #[test]
    fn counted_pages_stop_at_exact_boundaries() {
        for count in [0u64, 1, 99, 100, 101, 200, 3000, 10_000] {
            let mut requests = 0;
            let values = collect_pages(Some(count), |page| {
                requests += 1;
                Ok(Value::Array(
                    ((page as u64 - 1) * 100..count.min(page as u64 * 100))
                        .map(|i| json!({"filename": format!("file-{i}"), "status": "modified"}))
                        .collect(),
                ))
            })
            .unwrap();
            assert_eq!(requests, count.div_ceil(100));
            assert_eq!(entries(values, false).unwrap().len() as u64, count);
        }
    }

    #[test]
    fn counted_pages_reject_overflow_and_preserve_incomplete_validation() {
        assert!(collect_pages(Some(1), |_| Ok(json!([{}, {}]))).is_err());
        assert!(collect_pages(Some(1), |_| Ok(json!({}))).is_err());
        assert!(collect_pages(Some(10_001), |_| Ok(Value::Array(vec![json!({}); 100]))).is_err());
        let files = collect_pages(Some(2), |page| {
            Ok(if page == 1 {
                json!([{"filename":"one", "status":"modified"}])
            } else {
                json!([])
            })
        })
        .unwrap();
        assert!(
            verify_count(&json!({"changed_files":2}), &entries(files, false).unwrap()).is_err()
        );
        let duplicates = collect_pages(Some(2), |_| {
            Ok(json!([
                {"filename":"one", "status":"modified"},
                {"filename":"one", "status":"modified"}
            ]))
        })
        .unwrap();
        assert!(entries(duplicates, false).is_err());
        for metadata in [
            json!({}),
            json!({"changed_files":-1}),
            json!({"changed_files":"1"}),
        ] {
            assert!(changed_file_count(&metadata).is_err());
        }
    }

    #[test]
    fn uncounted_provider_pages_still_require_the_terminal_page() {
        let mut requests = 0;
        let files = collect_pages(None, |page| {
            requests += 1;
            Ok(if page == 1 { json!([{}]) } else { json!([]) })
        })
        .unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(requests, 2);
    }

    #[test]
    fn revisions_must_be_full_object_ids() {
        assert!(revision(&json!({"sha":"main"}), "/sha").is_err());
        assert_eq!(
            revision(&json!({"sha":"a".repeat(40)}), "/sha").unwrap(),
            "a".repeat(40)
        );
    }
}

#[cfg(test)]
mod pair_failure_tests {
    use super::*;
    use shared::{FailureKind, ReadFailure};

    #[test]
    fn paired_reads_preserve_access_and_uncertain_failures_over_skippable_ones() {
        for skippable in [FailureKind::Missing, FailureKind::TooLarge] {
            for severe in [FailureKind::Blocked, FailureKind::Other] {
                for reverse in [false, true] {
                    let low = Err(ReadFailure {
                        kind: skippable,
                        message: "skip".into(),
                    }
                    .into());
                    let high = Err(ReadFailure {
                        kind: severe,
                        message: "keep quota details".into(),
                    }
                    .into());
                    let error = if reverse {
                        combine_content_sides(high, low)
                    } else {
                        combine_content_sides(low, high)
                    }
                    .unwrap_err();
                    let failure = ReadFailure::from_error(error);
                    assert_eq!(failure.kind, severe);
                    assert_eq!(failure.message, "keep quota details");
                }
            }
        }
    }
}
