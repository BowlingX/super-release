use anyhow::{Context, Result};
use git2::Repository;
use indicatif::{ProgressBar, ProgressStyle};
use semver::Version;
use std::collections::hash_map::Entry;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::path::Path;

use crate::commit::{ConventionalCommit, parse_conventional_commit};
use crate::config::{BranchContext, Config};

/// All resolved tag information, computed once and shared across packages.
pub struct TagIndex {
    /// Tags matching per package: package_name → Vec<(tag_name, version)>
    per_package: HashMap<String, Vec<(String, Version)>>,
    /// ALL tag versions per package (unfiltered by reachability, normalized via
    /// `collision_key`), used to detect version collisions across branches.
    all_tag_versions: HashMap<String, HashSet<Version>>,
}

impl TagIndex {
    /// Build a tag index for all packages.
    pub fn build(
        repo: &Repository,
        packages: &[(String, bool)], // (name, is_root) pairs
        config: &Config,
        branch_ctx: &BranchContext,
        also_reachable_from: Option<git2::Oid>,
    ) -> Result<Self> {
        let tag_names = repo.tag_names(None)?;
        let pkg_regexes: Vec<(&str, bool, Option<regex::Regex>)> = packages
            .iter()
            .map(|(name, is_root)| {
                (
                    name.as_str(),
                    *is_root,
                    config.tag_match_regex(name, *is_root),
                )
            })
            .collect();

        struct Candidate {
            tag_name: String,
            tag_oid: git2::Oid,
            pkg_name: String,
            version: Version,
        }
        // Defer OID resolution until we know the tag is relevant.
        struct PreCandidate {
            tag_name: String,
            pkg_name: String,
            version: Version,
        }
        let mut pre_candidates: Vec<PreCandidate> = Vec::new();
        let mut matched_tag_names: HashSet<String> = HashSet::new();
        let mut all_tag_versions: HashMap<String, HashSet<Version>> = HashMap::new();

        for tag_name in tag_names.iter().flatten().flatten() {
            for (pkg_name, _is_root, tag_re) in &pkg_regexes {
                let Some(v) = extract_version_from_tag(tag_name, tag_re) else {
                    continue;
                };
                // Collect ALL versions (unfiltered) for collision detection.
                all_tag_versions
                    .entry(pkg_name.to_string())
                    .or_default()
                    .insert(collision_key(&v));
                if !version_matches_branch(&v, branch_ctx) {
                    continue;
                }
                matched_tag_names.insert(tag_name.to_string());
                pre_candidates.push(PreCandidate {
                    tag_name: tag_name.to_string(),
                    pkg_name: pkg_name.to_string(),
                    version: v,
                });
            }
        }

        let mut oid_cache: HashMap<String, Option<git2::Oid>> = HashMap::new();
        for name in &matched_tag_names {
            oid_cache.insert(name.clone(), tag_to_oid(repo, name)?);
        }

        let mut candidates: Vec<Candidate> = Vec::new();
        let mut pending_oids: HashSet<git2::Oid> = HashSet::new();

        for pc in pre_candidates {
            if let Some(&Some(tag_oid)) = oid_cache.get(&pc.tag_name) {
                pending_oids.insert(tag_oid);
                candidates.push(Candidate {
                    tag_name: pc.tag_name,
                    tag_oid,
                    pkg_name: pc.pkg_name,
                    version: pc.version,
                });
            }
        }

        // Single revwalk from HEAD (and `also_reachable_from`) — stops as soon as
        // all candidate OIDs are found.
        let mut reachable: HashSet<git2::Oid> = HashSet::new();
        if !pending_oids.is_empty() {
            let mut remaining = pending_oids;
            let mut revwalk = repo.revwalk()?;
            revwalk.push_head()?;
            if let Some(tip) = also_reachable_from {
                revwalk.push(tip)?;
            }

            for oid in revwalk {
                let oid = oid?;
                if remaining.remove(&oid) {
                    reachable.insert(oid);
                    if remaining.is_empty() {
                        break;
                    }
                }
            }
        }

        let mut per_package: HashMap<String, Vec<(String, Version)>> = HashMap::new();
        for c in candidates {
            if reachable.contains(&c.tag_oid) {
                per_package
                    .entry(c.pkg_name)
                    .or_default()
                    .push((c.tag_name, c.version));
            }
        }

        Ok(TagIndex {
            per_package,
            all_tag_versions,
        })
    }

    /// Find the latest version tag for a package (highest semver).
    pub fn latest_version(&self, package_name: &str) -> Option<(String, Version)> {
        self.per_package
            .get(package_name)?
            .iter()
            .max_by(|a, b| a.1.cmp(&b.1))
            .cloned()
    }

    /// Find the latest prerelease tag for a specific channel.
    pub fn latest_channel_version(
        &self,
        package_name: &str,
        channel: &str,
    ) -> Option<(String, Version)> {
        self.per_package
            .get(package_name)?
            .iter()
            .filter(|(_, v)| crate::version::prerelease_matches_channel(v.pre.as_str(), channel))
            .max_by(|a, b| a.1.cmp(&b.1))
            .cloned()
    }

    /// Check if a version already exists as a tag, regardless of which branch
    /// it was released on or whether that tag is reachable from HEAD. Since
    /// version equality includes the prerelease identifier, a stable query only
    /// matches stable tags and a prerelease query only its own channel tags.
    pub fn version_exists(&self, package_name: &str, version: &Version) -> bool {
        self.all_tag_versions
            .get(package_name)
            .is_some_and(|versions| versions.contains(&collision_key(version)))
    }

    /// Test-only: build an index from raw tag versions (stable and prerelease),
    /// with no per-package reachability data.
    #[cfg(test)]
    pub fn from_tag_versions(versions: HashMap<String, HashSet<Version>>) -> Self {
        let all_tag_versions = versions
            .into_iter()
            .map(|(pkg, vs)| (pkg, vs.iter().map(collision_key).collect()))
            .collect();
        TagIndex {
            per_package: HashMap::new(),
            all_tag_versions,
        }
    }
}

/// Collision key: tags like `1.0.1+ci.7` and `1.0.1` name the same release,
/// but semver's `Eq`/`Hash` include build metadata — compare without it.
fn collision_key(v: &Version) -> Version {
    let mut key = v.clone();
    key.build = semver::BuildMetadata::EMPTY;
    key
}

fn extract_version_from_tag(tag_name: &str, tag_re: &Option<regex::Regex>) -> Option<Version> {
    let re = tag_re.as_ref()?;
    let caps = re.captures(tag_name)?;
    Version::parse(&caps["version"]).ok()
}

fn version_matches_branch(v: &Version, branch_ctx: &BranchContext) -> bool {
    match &branch_ctx.prerelease {
        None => v.pre.is_empty(),
        Some(channel) => {
            v.pre.is_empty() || crate::version::prerelease_matches_channel(v.pre.as_str(), channel)
        }
    }
}

/// The commits read by [`get_commits_since`], with the parent links of every
/// commit in the walk (conventional or not).
#[derive(Default)]
pub struct CommitWalk {
    /// Conventional commits, in topological order (children before parents).
    pub commits: Vec<ConventionalCommit>,
    /// Walk position of each entry of `commits`.
    positions: Vec<u32>,
    /// Walk position of every commit read.
    position_of: HashMap<git2::Oid, u32>,
    /// In-walk parents by walk position.
    parents: Vec<Vec<u32>>,
}

/// Commits of a [`CommitWalk`]: one bit per walk position.
pub struct CommitSet(Vec<u64>);

impl CommitSet {
    fn insert(&mut self, position: u32) -> bool {
        let (word, bit) = (position as usize / 64, 1u64 << (position % 64));
        let new = self.0[word] & bit == 0;
        self.0[word] |= bit;
        new
    }

    fn has(&self, position: u32) -> bool {
        self.0[position as usize / 64] & (1u64 << (position % 64)) != 0
    }
}

impl CommitWalk {
    fn empty_set(&self) -> CommitSet {
        CommitSet(vec![0; self.parents.len().div_ceil(64)])
    }

    /// `oids` and the commits of the walk reachable from them; one the walk did
    /// not read adds nothing.
    ///
    /// A release boundary must be applied with this, not with the position of
    /// the boundary commit in the walk: after a merge, commits that are not
    /// part of the tagged release can be listed behind the tagged commit.
    pub fn reachable_from(&self, oids: &[git2::Oid]) -> CommitSet {
        let mut set = self.empty_set();
        let mut stack: Vec<u32> = oids
            .iter()
            .filter_map(|oid| self.position_of.get(oid).copied())
            .collect();
        while let Some(next) = stack.pop() {
            if set.insert(next) {
                stack.extend(&self.parents[next as usize]);
            }
        }
        set
    }

    /// The commits of the walk that both `a` and `b` contain. Neither has to be
    /// in the walk: a merge base it did not read is behind its boundary, and so
    /// is everything that one contains.
    pub fn shared_history(
        &self,
        repo: &Repository,
        a: git2::Oid,
        b: git2::Oid,
    ) -> Result<CommitSet> {
        match repo.merge_bases(a, b) {
            Ok(bases) => Ok(self.reachable_from(&bases)),
            Err(e) if e.code() == git2::ErrorCode::NotFound => Ok(self.empty_set()),
            Err(e) => Err(e).context("Failed to find the merge base"),
        }
    }

    /// `oid` and the commits of the walk it is reachable from; `None` when the
    /// walk did not read `oid`.
    pub fn descended_from(&self, oid: git2::Oid) -> Option<CommitSet> {
        let of = *self.position_of.get(&oid)?;
        let mut set = self.empty_set();
        set.insert(of);
        // Children are listed before their parents.
        for position in (0..of).rev() {
            if self.parents[position as usize].iter().any(|&p| set.has(p)) {
                set.insert(position);
            }
        }
        Some(set)
    }

    /// Whether `commits[index]` is in `set`.
    pub fn contains(&self, set: &CommitSet, index: usize) -> bool {
        set.has(self.positions[index])
    }
}

/// The raw `git log` of the commits reachable from HEAD (and from
/// `also_from`) but not from `since`, one `\x1e`-led record per commit.
fn read_git_log(
    repo_path: &Path,
    since: Option<git2::Oid>,
    also_from: Option<git2::Oid>,
) -> Result<String> {
    // `%n%x1f` emits the \x1f sentinel regardless of whether the body ends with a
    // newline — some tools (e.g. GitHub's squash-merge API) omit it, and blank-line
    // counting would otherwise silently drop `files_changed`.
    let mut cmd = std::process::Command::new("git");
    cmd.args([
        "log",
        "--format=%x1e%H%x09%P%x09%B%n%x1f",
        "--name-only",
        "--topo-order",
        "HEAD",
    ])
    .current_dir(repo_path);
    if let Some(tip) = also_from {
        cmd.arg(tip.to_string());
    }
    if let Some(since) = since {
        cmd.arg(format!("^{since}"));
    }

    let output = cmd.output().context("Failed to run git log")?;
    if !output.status.success() {
        anyhow::bail!(
            "git log failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Get the commits reachable from HEAD (and from `also_from`), optionally only
/// those not reachable from `since`.
/// Uses `git log --name-only` for fast file-change detection (leverages git's pack caching).
pub fn get_commits_since(
    repo: &Repository,
    repo_path: &Path,
    since: Option<git2::Oid>,
    also_from: Option<git2::Oid>,
) -> Result<CommitWalk> {
    if matches!(repo.head(), Err(e) if e.code() == git2::ErrorCode::UnbornBranch) {
        return Ok(CommitWalk::default());
    }

    let spinner = ProgressBar::new_spinner();
    spinner.set_style(
        ProgressStyle::default_spinner()
            .template("  {spinner:.cyan} Reading commits...")
            .unwrap(),
    );
    spinner.enable_steady_tick(std::time::Duration::from_millis(80));

    let raw_output = read_git_log(repo_path, since, also_from).inspect_err(|_| {
        spinner.finish_and_clear();
    })?;

    let mut commits = Vec::new();
    let mut positions = Vec::new();
    let mut position_of: HashMap<git2::Oid, u32> = HashMap::new();
    let mut parent_oids: Vec<Vec<git2::Oid>> = Vec::new();

    for record in raw_output.split('\x1e') {
        if record.is_empty() {
            continue;
        }

        let Some((msg_section, files_section)) = record.split_once('\x1f') else {
            continue;
        };

        let mut msg_lines = msg_section.lines();
        let Some(header) = msg_lines.next() else {
            continue;
        };
        let Some((hash, rest)) = header.split_once('\t') else {
            continue;
        };
        let Some((parent_hashes, first_msg_line)) = rest.split_once('\t') else {
            continue;
        };
        let Ok(oid) = git2::Oid::from_str(hash) else {
            continue;
        };
        let position = parent_oids.len() as u32;
        position_of.insert(oid, position);
        parent_oids.push(
            parent_hashes
                .split(' ')
                .filter_map(|p| git2::Oid::from_str(p).ok())
                .collect(),
        );

        let mut message_lines = vec![first_msg_line.to_string()];
        for line in msg_lines {
            message_lines.push(line.to_string());
        }
        while message_lines.last().map(|l| l.is_empty()).unwrap_or(false) {
            message_lines.pop();
        }

        let files: Vec<String> = files_section
            .lines()
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect();

        let full_message = message_lines.join("\n");
        let hash8 = &hash[..8.min(hash.len())];

        if let Some(mut parsed) = parse_conventional_commit(hash8, &full_message) {
            parsed.oid = Some(oid);
            parsed.files_changed = files;
            commits.push(parsed);
            positions.push(position);
            spinner.tick();
        }
    }

    spinner.finish_and_clear();

    // Parents behind the walk's boundary were not read and are dropped.
    let parents = parent_oids
        .iter()
        .map(|oids| {
            oids.iter()
                .filter_map(|oid| position_of.get(oid).copied())
                .collect()
        })
        .collect();

    Ok(CommitWalk {
        commits,
        positions,
        position_of,
        parents,
    })
}

/// The commit `branch` points at: its remote-tracking ref when there is one,
/// else the local branch.
pub fn branch_tip(repo: &Repository, remote: &str, branch: &str) -> Option<git2::Oid> {
    [
        format!("refs/remotes/{remote}/{branch}"),
        format!("refs/heads/{branch}"),
    ]
    .iter()
    .find_map(|name| Some(repo.find_reference(name).ok()?.peel_to_commit().ok()?.id()))
}

/// A commit every one of `oids` descends from (or is); `None` without one.
///
/// Any such commit bounds the walk, so this takes the first one a single pass
/// finds: `merge_base_octopus` runs one graph walk per commit instead.
pub fn common_ancestor(repo: &Repository, oids: &[git2::Oid]) -> Option<git2::Oid> {
    struct Visit {
        /// The `oids` (one bit each) this commit is reachable from.
        reached: Vec<u64>,
        time: i64,
        parents: Vec<git2::Oid>,
        queued: bool,
    }

    if let [only] = oids {
        return Some(*only);
    }
    let words = oids.len().div_ceil(64);
    let load = |oid: git2::Oid| {
        let commit = repo.find_commit(oid).ok()?;
        Some(Visit {
            reached: vec![0; words],
            time: commit.time().seconds(),
            parents: commit.parent_ids().collect(),
            queued: false,
        })
    };

    let mut visits: HashMap<git2::Oid, Visit> = HashMap::new();
    let mut queue = BinaryHeap::new();
    for (i, &oid) in oids.iter().enumerate() {
        let visit = match visits.entry(oid) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(load(oid)?),
        };
        visit.reached[i / 64] |= 1 << (i % 64);
        if !visit.queued {
            visit.queued = true;
            queue.push((visit.time, oid));
        }
    }

    // Newest first, so a commit is usually visited after its children; one
    // that is reached from more of `oids` later is queued again.
    while let Some((_, oid)) = queue.pop() {
        let visit = visits.get_mut(&oid)?;
        visit.queued = false;
        let reached = visit.reached.clone();
        if reached
            .iter()
            .map(|w| w.count_ones() as usize)
            .sum::<usize>()
            == oids.len()
        {
            return Some(oid);
        }
        for parent in visit.parents.clone() {
            let seen = match visits.entry(parent) {
                Entry::Occupied(entry) => entry.into_mut(),
                // A parent missing from a shallow clone ends that line of history.
                Entry::Vacant(entry) => match load(parent) {
                    Some(visit) => entry.insert(visit),
                    None => continue,
                },
            };
            let mut gained = false;
            for (have, new) in seen.reached.iter_mut().zip(&reached) {
                gained |= *new & !*have != 0;
                *have |= new;
            }
            if gained && !seen.queued {
                seen.queued = true;
                queue.push((seen.time, parent));
            }
        }
    }
    None
}

/// Find the commit OID that first introduced a file (e.g. a package manifest).
/// Returns `None` if the file has no git history (uncommitted / not found).
pub fn find_file_introduction_oid(
    _repo: &Repository,
    repo_root: &Path,
    file_path: &Path,
) -> Option<git2::Oid> {
    use std::process::Command;

    // `git log --diff-filter=A --format=%H -- <path>` returns the commit(s)
    // that added the file. The last line is the original introduction commit.
    let output = Command::new("git")
        .args(["log", "--diff-filter=A", "--format=%H", "--"])
        .arg(file_path.to_str()?)
        .current_dir(repo_root)
        .output()
        .ok()?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let last_hash = stdout.trim().lines().last()?;
    git2::Oid::from_str(last_hash).ok()
}

/// Fetch the remote tracking branch and check if local is behind.
/// Returns an error if the remote has commits not present locally.
pub fn check_branch_up_to_date(
    repo_root: &Path,
    repo: &Repository,
    branch_name: &str,
) -> Result<()> {
    let Ok(local_ref) = repo.find_branch(branch_name, git2::BranchType::Local) else {
        return Ok(());
    };

    let Ok(upstream) = local_ref.upstream() else {
        return Ok(());
    };

    let upstream_name = upstream.get().name().unwrap_or("");
    let remote_name = upstream_name
        .strip_prefix("refs/remotes/")
        .and_then(|s| s.split('/').next())
        .unwrap_or("origin");

    let spinner = ProgressBar::new_spinner();
    spinner.set_style(
        ProgressStyle::default_spinner()
            .template("  {spinner:.cyan} Fetching {msg}...")
            .unwrap(),
    );
    spinner.set_message(format!("{}/{}", remote_name, branch_name));
    spinner.enable_steady_tick(std::time::Duration::from_millis(80));

    let status = std::process::Command::new("git")
        .args(["fetch", remote_name, branch_name, "--quiet"])
        .current_dir(repo_root)
        .status();

    spinner.finish_and_clear();

    if let Ok(s) = status
        && !s.success()
    {
        return Ok(());
    }

    // Re-read upstream after fetch
    let local_ref = repo.find_branch(branch_name, git2::BranchType::Local)?;
    let Ok(upstream) = local_ref.upstream() else {
        return Ok(());
    };

    let local_oid = local_ref.get().peel_to_commit()?.id();
    let remote_oid = upstream.get().peel_to_commit()?.id();

    if local_oid == remote_oid {
        return Ok(());
    }

    let (_, behind) = repo.graph_ahead_behind(local_oid, remote_oid)?;
    if behind > 0 {
        anyhow::bail!(
            "Local branch '{}' is {} commit(s) behind its remote. \
             Pull the latest changes before releasing.",
            branch_name,
            behind
        );
    }

    Ok(())
}

/// The commit a revision (a SHA, tag or branch) names.
pub fn resolve_commit(repo: &Repository, revision: &str) -> Result<git2::Oid> {
    let commit = repo
        .revparse_single(revision)
        .and_then(|object| object.peel_to_commit())
        .with_context(|| format!("'{revision}' is not a commit in this repository"))?;
    Ok(commit.id())
}

/// The full SHA of the commit HEAD points at; `None` on an unborn branch.
pub fn head_sha(repo: &Repository) -> Option<String> {
    let commit = repo.head().ok()?.peel_to_commit().ok()?;
    Some(commit.id().to_string())
}

pub fn create_tag(repo: &Repository, tag_name: &str, message: &str) -> Result<()> {
    let head = repo.head()?.peel_to_commit()?;
    let sig = repo.signature()?;
    repo.tag(tag_name, head.as_object(), &sig, message, false)?;
    Ok(())
}

pub fn tag_to_oid(repo: &Repository, tag_name: &str) -> Result<Option<git2::Oid>> {
    match repo.resolve_reference_from_short_name(tag_name) {
        Ok(reference) => {
            let commit = reference.peel_to_commit()?;
            Ok(Some(commit.id()))
        }
        Err(_) => Ok(None),
    }
}

/// Which of `tags` already exist on the remote, mapped to the commit OID
/// they point (or peel) to.
pub fn remote_existing_tags(
    repo_root: &Path,
    remote: &str,
    tags: &[String],
) -> Result<HashMap<String, String>> {
    if tags.is_empty() {
        return Ok(HashMap::new());
    }

    let mut cmd = std::process::Command::new("git");
    cmd.arg("ls-remote")
        .arg("--tags")
        .arg(remote)
        .current_dir(repo_root);
    for tag in tags {
        cmd.arg(format!("refs/tags/{}", tag));
    }

    let output = cmd.output().context("Failed to run git ls-remote")?;
    if !output.status.success() {
        anyhow::bail!(
            "git ls-remote failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut existing = HashMap::new();
    for line in stdout.lines() {
        let Some((oid, refname)) = line.split_once('\t') else {
            continue;
        };
        // Annotated tags list the tag object plus a peeled "^{}" line with
        // the commit; prefer the peeled OID.
        if let Some(name) = refname.strip_suffix("^{}") {
            if let Some(name) = name.strip_prefix("refs/tags/") {
                existing.insert(name.to_string(), oid.to_string());
            }
        } else if let Some(name) = refname.strip_prefix("refs/tags/") {
            existing
                .entry(name.to_string())
                .or_insert_with(|| oid.to_string());
        }
    }
    Ok(existing)
}
