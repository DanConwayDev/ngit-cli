use std::{
    env::current_dir,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use bitcoin_hashes::sha1::Hash as Sha1Hash;
use git2::{DiffOptions, Oid, Sort};
pub use identify_ahead_behind::identify_ahead_behind;
use nostr::prelude::Tags;
use nostr_url::NostrUrlDecoded;

use crate::git_events::{get_commit_id_from_patch, tag_value};
/// Variables through which git points a command at one particular
/// repository, as listed by `git rev-parse --local-env-vars`. Git exports
/// them to hooks and to commands run by `git rebase --exec`, where they take
/// precedence over the working directory.
pub const REPOSITORY_ENV_VARS: [&str; 15] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
];

/// Stop a git command inheriting the repository of an enclosing git process,
/// so it acts on its working directory. Without this, a command meant for a
/// scratch repository edits the repository whose hook or rebase started the
/// process.
pub fn detach_from_inherited_repository(
    command: &mut std::process::Command,
) -> &mut std::process::Command {
    for variable in REPOSITORY_ENV_VARS {
        command.env_remove(variable);
    }
    command
}

pub(crate) mod credentials;
pub mod identify_ahead_behind;
pub mod nostr_url;
pub(crate) mod remote_helper;
pub mod utils;

/// Return whether Git should dispatch this URL to a remote helper instead of
/// ngit attempting to parse and operate on it through libgit2.
pub fn is_git_remote_helper_url(url: &str) -> bool {
    remote_helper::handles_url(url)
}

/// Reject URL schemes that cannot safely represent repository Git servers.
pub fn validate_git_server_clone_url(url: &str) -> anyhow::Result<()> {
    remote_helper::validate_clone_url(url)
}

#[cfg(test)]
pub(crate) mod test_helpers;

pub struct Repo {
    pub git_repo: git2::Repository,
}

impl Repo {
    pub fn discover() -> Result<Self> {
        let directory = current_dir()
            .context("couldn't read the current directory. Change to an existing directory.")?;
        Self::from_repository(git2::Repository::discover(&directory).with_context(|| {
            format!(
                "couldn't open a Git repository from {}.\nRun this command inside your repository.",
                directory.display()
            )
        })?)
    }
    pub fn from_path(path: &PathBuf) -> Result<Self> {
        Self::from_repository(git2::Repository::open(path).with_context(|| {
            format!(
                "couldn't open the Git repository at {}.\nCheck the path and access permissions.",
                path.display()
            )
        })?)
    }

    fn from_repository(git_repo: git2::Repository) -> Result<Self> {
        // NIP-34 commit IDs in ngit are 20 bytes. libgit2 2 can also open
        // repositories whose IDs would be truncated by oid_to_sha1.
        if git_repo.object_format() != git2::ObjectFormat::Sha1 {
            bail!(
                "Unsupported Git object format at {}. Use a SHA-1 repository with ngit.",
                git_repo.path().display()
            );
        }
        Ok(Self { git_repo })
    }

    /// Git remote helpers may be invoked from a working tree or a bare
    /// repository. Use the worktree root when present, otherwise use the
    /// Git directory.
    pub fn workdir_or_git_dir(&self) -> &Path {
        self.git_repo
            .workdir()
            .unwrap_or_else(|| self.git_repo.path())
    }
}

// pub type CommitId = [u8; 7];
// pub type Sha1 = [u8; 20];

pub trait RepoActions {
    fn get_path(&self) -> Result<&Path>;
    fn get_origin_url(&self) -> Result<String>;
    fn get_remote_branch_names(&self) -> Result<Vec<String>>;
    fn get_local_branch_names(&self) -> Result<Vec<String>>;
    fn get_origin_main_or_master_branch(&self) -> Result<(&str, Sha1Hash)>;
    fn get_local_main_or_master_branch(&self) -> Result<(&str, Sha1Hash)>;
    fn get_main_or_master_branch(&self) -> Result<(&str, Sha1Hash)>;
    /// Read the target branch (short name, e.g. `main`) that a remote's HEAD
    /// symref (`refs/remotes/<remote>/HEAD`) points at, if recorded. Returns
    /// `None` when the remote has no recorded HEAD symref.
    fn get_remote_head_branch_name(&self, remote: &str) -> Result<Option<String>>;
    /// Read the local HEAD symref target branch (short name, e.g. `main`),
    /// if HEAD is a symbolic ref to a `refs/heads/*` branch.
    fn get_local_head_branch_name(&self) -> Result<Option<String>>;
    /// Resolve the repository's default branch short name (e.g. `main`,
    /// `master`, `develop`). Resolution hierarchy, most-to-least authoritative:
    ///   1. `declared` — the name declared by the nostr repo-state event's
    ///      `HEAD` tag (when the named branch exists locally or on a remote).
    ///   2. any remote's HEAD symref (`refs/remotes/<remote>/HEAD`).
    ///   3. the local HEAD symref / `init.defaultBranch`.
    ///   4. the `main`/`master` name guess.
    ///
    /// Returns `None` when nothing resolves.
    fn get_default_branch_name(&self, declared: Option<&str>) -> Result<Option<String>>;
    /// Collect the tip commit of every visible copy of the default branch: the
    /// local branch plus every remote's copy (`<remote>/<default>`).
    /// Deduplicated. `declared` is the optional nostr-declared default branch
    /// name (see `get_default_branch_name`). Used to identify the fork point of
    /// a proposal regardless of which remote has the most advanced view of the
    /// default branch.
    fn get_default_branch_tips(&self, declared: Option<&str>) -> Result<Vec<Sha1Hash>>;
    /// Collect every visible local and remote tip for a named branch.
    fn get_branch_tips(&self, branch: &str) -> Result<Vec<Sha1Hash>>;
    /// Given a proposal tip, choose the merge-base against the most advanced
    /// default branch tip (the one that excludes the most commits from the
    /// proposal). Returns `None` if no default branch is visible. `declared` is
    /// the optional nostr-declared default branch name.
    fn get_most_advanced_merge_base_with_default(
        &self,
        tip: &Sha1Hash,
        declared: Option<&str>,
    ) -> Result<Option<Sha1Hash>>;
    /// Compute the most advanced merge base against every visible copy of a
    /// named target branch.
    fn get_most_advanced_merge_base_with_branch(
        &self,
        tip: &Sha1Hash,
        branch: &str,
    ) -> Result<Option<Sha1Hash>>;
    /// Commits in `tip` that are not reachable from a named target branch.
    fn get_commits_ahead_of_branch(&self, tip: &Sha1Hash, branch: &str) -> Result<Vec<Sha1Hash>>;
    /// Commits in `tip` that are not reachable from any visible default branch
    /// (local or any remote). Returns the commits oldest-first (already
    /// reversed) and a human label for the default branch used as the base.
    /// `declared` is the optional nostr-declared default branch name. Falls
    /// back to `get_main_or_master_branch` when no default branch is found.
    fn get_commits_ahead_of_default(
        &self,
        tip: &Sha1Hash,
        declared: Option<&str>,
    ) -> Result<(Vec<Sha1Hash>, String)>;
    fn get_checked_out_branch_name(&self) -> Result<String>;
    fn get_tip_of_branch(&self, branch_name: &str) -> Result<Sha1Hash>;
    fn get_commit_or_tip_of_reference(&self, reference: &str) -> Result<Sha1Hash>;
    fn get_root_commit(&self) -> Result<Sha1Hash>;
    fn does_commit_exist(&self, commit: &str) -> Result<bool>;
    fn get_head_commit(&self) -> Result<Sha1Hash>;
    fn get_commit_parent(&self, commit: &Sha1Hash) -> Result<Sha1Hash>;
    fn get_merge_base(&self, a: &Sha1Hash, b: &Sha1Hash) -> Result<Sha1Hash>;
    fn get_commit_message(&self, commit: &Sha1Hash) -> Result<String>;
    fn get_commit_message_summary(&self, commit: &Sha1Hash) -> Result<String>;
    #[allow(clippy::doc_link_with_quotes)]
    /// returns vector ["name", "email", "unixtime", "offset"]
    /// eg ["joe bloggs", "joe@pm.me", "12176","-300"]
    fn get_commit_author(&self, commit: &Sha1Hash) -> Result<Vec<String>>;
    #[allow(clippy::doc_link_with_quotes)]
    /// returns vector ["name", "email", "unixtime", "offset"]
    /// eg ["joe bloggs", "joe@pm.me", "12176","-300"]
    fn get_commit_comitter(&self, commit: &Sha1Hash) -> Result<Vec<String>>;
    fn get_commit_committer_time(&self, commit: &Sha1Hash) -> Result<i64>;
    fn find_best_guess_parent_commit(&self, patch_timestamp: i64) -> Result<Option<Sha1Hash>>;
    fn get_commits_ahead_behind(
        &self,
        base_commit: &Sha1Hash,
        latest_commit: &Sha1Hash,
    ) -> Result<(Vec<Sha1Hash>, Vec<Sha1Hash>)>;
    fn get_refs(&self, commit: &Sha1Hash) -> Result<Vec<String>>;
    // including (un)staged changes and (un)tracked files
    fn has_outstanding_changes(&self) -> Result<bool>;
    // true when a merge is in progress (e.g. `git merge` stopped on conflicts
    // and left MERGE_HEAD behind, awaiting resolution and `git commit`)
    fn merge_in_progress(&self) -> Result<bool>;
    fn make_patch_from_commit(
        &self,
        commit: &Sha1Hash,
        series_count: &Option<(u64, u64)>,
    ) -> Result<String>;
    fn are_commits_too_big_for_patches(&self, commits: &[Sha1Hash]) -> bool;
    fn do_commits_contain_submodules(&self, commits: &[Sha1Hash]) -> bool;
    fn extract_commit_pgp_signature(&self, commit: &Sha1Hash) -> Result<String>;
    fn checkout(&self, ref_name: &str) -> Result<Sha1Hash>;
    fn create_branch_at_commit(&self, branch_name: &str, commit: &str) -> Result<()>;
    fn apply_patch_chain(
        &self,
        branch_name: &str,
        patch_and_ancestors: Vec<nostr::prelude::Event>,
    ) -> Result<Vec<nostr::prelude::Event>>;
    fn create_commit_from_patch(
        &self,
        patch: &nostr::prelude::Event,
        parent_commit_id_override: Option<String>,
    ) -> Result<Oid>;
    fn parse_starting_commits(&self, starting_commits: &str) -> Result<Vec<Sha1Hash>>;
    fn ancestor_of(&self, decendant: &Sha1Hash, ancestor: &Sha1Hash) -> Result<bool>;
    fn get_upstream_for_branch(&self, branch_name: &str) -> Result<Option<String>>;
    /// Return the remote configured by `branch.<name>.remote`, even when the
    /// corresponding remote-tracking reference does not currently exist.
    fn get_upstream_remote_for_branch(&self, branch_name: &str) -> Result<Option<String>>;
    fn get_git_config_item(&self, item: &str, global: Option<bool>) -> Result<Option<String>>;
    fn save_git_config_item(&self, item: &str, value: &str, global: bool) -> Result<()>;
    fn remove_git_config_item(&self, item: &str, global: bool) -> Result<bool>;
    #[allow(async_fn_in_trait)]
    async fn get_first_nostr_remote_when_in_ngit_binary(
        &self,
    ) -> Result<Option<(String, NostrUrlDecoded)>>;
}

impl RepoActions for Repo {
    fn get_path(&self) -> Result<&Path> {
        self.git_repo.workdir().context(
            "failed to find repository working directory (bare repositories are not supported)",
        )
    }

    fn get_origin_url(&self) -> Result<String> {
        Ok(self
            .git_repo
            .find_remote("origin")
            .context("failed to find origin")?
            .url()
            .context("failed to find origin url")?
            .to_string())
    }

    fn get_origin_main_or_master_branch(&self) -> Result<(&str, Sha1Hash)> {
        let main_branch_name = {
            let remote_branches = self
                .get_remote_branch_names()
                .context("failed to find any local branches")?;
            if remote_branches.contains(&"origin/main".to_string()) {
                "origin/main"
            } else if remote_branches.contains(&"origin/master".to_string()) {
                "origin/master"
            } else {
                bail!("no main or master branch locally in this git repository to initiate from",)
            }
        };

        let tip = self
            .get_tip_of_branch(main_branch_name)
            .context(format!(
                "branch {main_branch_name} was listed as a remote branch but failed to get its tip commit id",
            ))?;

        Ok((main_branch_name, tip))
    }

    fn get_local_main_or_master_branch(&self) -> Result<(&str, Sha1Hash)> {
        let main_branch_name = {
            let local_branches = self
                .get_local_branch_names()
                .context("failed to find any local branches")?;
            if local_branches.contains(&"main".to_string()) {
                "main"
            } else if local_branches.contains(&"master".to_string()) {
                "master"
            } else {
                bail!("no main or master branch locally in this git repository to initiate from",)
            }
        };

        let tip = self
            .get_tip_of_branch(main_branch_name)
            .context(format!(
                "branch {main_branch_name} was listed as a local branch but failed to get its tip commit id",
            ))?;

        Ok((main_branch_name, tip))
    }

    fn get_main_or_master_branch(&self) -> Result<(&str, Sha1Hash)> {
        if let Ok(main_tuple) = self
            .get_origin_main_or_master_branch()
            .context("the default branches (main or master) do not exist")
        {
            Ok(main_tuple)
        } else {
            self.get_local_main_or_master_branch()
                .context("the default branches (main or master) do not exist")
        }
    }

    fn get_remote_head_branch_name(&self, remote: &str) -> Result<Option<String>> {
        // git records a remote's default branch as a symbolic ref
        // `refs/remotes/<remote>/HEAD` -> `refs/remotes/<remote>/<branch>`.
        let symref = format!("refs/remotes/{remote}/HEAD");
        let Ok(reference) = self.git_repo.find_reference(&symref) else {
            return Ok(None);
        };
        // Only honour an actual symbolic ref; a direct ref carries no branch
        // name we can resolve back to a short name.
        let target = match reference.symbolic_target() {
            Ok(Some(t)) => t,
            _ => return Ok(None),
        };
        // target looks like `refs/remotes/<remote>/<branch>`; strip the prefix
        // to recover the short branch name.
        let prefix = format!("refs/remotes/{remote}/");
        Ok(target.strip_prefix(&prefix).map(ToString::to_string))
    }

    fn get_local_head_branch_name(&self) -> Result<Option<String>> {
        let Ok(head) = self.git_repo.find_reference("HEAD") else {
            return Ok(None);
        };
        let target = match head.symbolic_target() {
            Ok(Some(t)) => t,
            _ => return Ok(None),
        };
        Ok(target.strip_prefix("refs/heads/").map(ToString::to_string))
    }

    fn get_default_branch_name(&self, declared: Option<&str>) -> Result<Option<String>> {
        // a branch name is usable if a copy of it exists locally or on any
        // remote (`<remote>/<name>`).
        let exists = |name: &str| {
            self.get_branch_tips(name)
                .is_ok_and(|tips| !tips.is_empty())
        };

        // 1. the nostr-declared default branch, when it actually exists.
        if let Some(name) = declared {
            if !name.is_empty() && exists(name) {
                return Ok(Some(name.to_string()));
            }
        }

        // 2. any remote's recorded HEAD symref.
        if let Ok(remote_names) = self.git_repo.remotes() {
            for remote in remote_names.iter().flatten() {
                if let Ok(Some(name)) = self.get_remote_head_branch_name(remote) {
                    if exists(&name) {
                        return Ok(Some(name));
                    }
                }
            }
        }

        // 3. the local HEAD symref, but ONLY when the branch is unborn — i.e. HEAD
        //    points at a `refs/heads/<name>` that has no commit yet. On a fresh repo
        //    this reflects `init.defaultBranch`. On a born repo HEAD is merely the
        //    checked-out branch (often a feature branch), which is not a default-branch
        //    signal, so it must not be selected here.
        if let Ok(Some(name)) = self.get_local_head_branch_name() {
            let unborn = self
                .git_repo
                .find_branch(&name, git2::BranchType::Local)
                .is_err();
            if unborn && exists(&name) {
                return Ok(Some(name));
            }
        }

        // 4. last-resort name guess.
        if exists("main") {
            Ok(Some("main".to_string()))
        } else if exists("master") {
            Ok(Some("master".to_string()))
        } else {
            Ok(None)
        }
    }

    fn get_default_branch_tips(&self, declared: Option<&str>) -> Result<Vec<Sha1Hash>> {
        let Some(default) = self.get_default_branch_name(declared)? else {
            return Ok(vec![]);
        };

        self.get_branch_tips(&default)
    }

    fn get_branch_tips(&self, branch: &str) -> Result<Vec<Sha1Hash>> {
        // `refs/remotes/<remote>/HEAD` is a symbolic convenience ref, not a
        // branch named `HEAD`. Treating it as one makes an explicit Git
        // revision such as `--base HEAD` resolve to the remote default branch.
        if branch == "HEAD" {
            return Ok(vec![]);
        }
        let mut branch_names: Vec<String> = vec![];

        // local copy of the default branch.
        if self
            .get_local_branch_names()
            .unwrap_or_default()
            .iter()
            .any(|b| b == branch)
        {
            branch_names.push(branch.to_string());
        }

        // Every configured remote's exact copy of the branch. Suffix matching
        // is unsafe here: `origin/release/2.x` is not a branch named `2.x`.
        if let (Ok(remote_branches), Ok(remote_names)) =
            (self.get_remote_branch_names(), self.git_repo.remotes())
        {
            for remote in remote_names.iter().flatten() {
                let name = format!("{remote}/{branch}");
                if remote_branches.contains(&name) {
                    branch_names.push(name);
                }
            }
        }

        let mut tips: Vec<Sha1Hash> = vec![];
        for name in branch_names {
            if let Ok(tip) = self.get_tip_of_branch(&name) {
                if !tips.contains(&tip) {
                    tips.push(tip);
                }
            }
        }
        Ok(tips)
    }

    fn get_most_advanced_merge_base_with_default(
        &self,
        tip: &Sha1Hash,
        declared: Option<&str>,
    ) -> Result<Option<Sha1Hash>> {
        // For each candidate default branch tip, the merge-base with `tip` is
        // the fork point relative to that branch. The *most advanced* fork
        // point is the one that is a descendant of (or equal to) all the
        // others: it excludes the most commits from the proposal. This means a
        // default branch that has advanced on any remote (or locally) is
        // respected even when another remote's view of the default branch is
        // stale.
        let Some(default) = self.get_default_branch_name(declared)? else {
            return Ok(None);
        };
        self.get_most_advanced_merge_base_with_branch(tip, &default)
    }

    fn get_most_advanced_merge_base_with_branch(
        &self,
        tip: &Sha1Hash,
        branch: &str,
    ) -> Result<Option<Sha1Hash>> {
        let candidate_bases: Vec<Sha1Hash> = self
            .get_branch_tips(branch)?
            .iter()
            .filter_map(|default_tip| self.get_merge_base(tip, default_tip).ok())
            .collect();

        let mut best: Option<Sha1Hash> = None;
        for base in candidate_bases {
            best = match best {
                None => Some(base),
                Some(current) => {
                    if base == current {
                        Some(current)
                    } else if self.ancestor_of(&base, &current).unwrap_or(false) {
                        // base is further along than current
                        Some(base)
                    } else {
                        // current is further along (or unrelated); keep current
                        Some(current)
                    }
                }
            };
        }
        Ok(best)
    }

    fn get_commits_ahead_of_branch(&self, tip: &Sha1Hash, branch: &str) -> Result<Vec<Sha1Hash>> {
        let base = self
            .get_most_advanced_merge_base_with_branch(tip, branch)?
            .with_context(|| {
                format!("target branch '{branch}' does not exist locally or on a remote")
            })?;
        let (mut ahead, _) = self.get_commits_ahead_behind(&base, tip)?;
        ahead.reverse();
        Ok(ahead)
    }

    fn get_commits_ahead_of_default(
        &self,
        tip: &Sha1Hash,
        declared: Option<&str>,
    ) -> Result<(Vec<Sha1Hash>, String)> {
        // The fork point is the merge-base against the most advanced default
        // branch visible (local + every remote). Computing `ahead` against that
        // fork point means commits already merged into the default branch via
        // *any* remote are excluded from the proposal — they are not part of
        // the contributor's change.
        if let Some(base) = self.get_most_advanced_merge_base_with_default(tip, declared)? {
            let (mut ahead, _) = self.get_commits_ahead_behind(&base, tip)?;
            ahead.reverse();
            let label = self
                .get_default_branch_name(declared)
                .ok()
                .flatten()
                .unwrap_or_else(|| "the default branch".to_string());
            Ok((ahead, label))
        } else {
            // No default branch visible anywhere; fall back to the legacy
            // single-branch behaviour.
            let (name, main_tip) = self.get_main_or_master_branch()?;
            let (mut ahead, _) = self.get_commits_ahead_behind(&main_tip, tip)?;
            ahead.reverse();
            Ok((ahead, name.to_string()))
        }
    }

    fn get_local_branch_names(&self) -> Result<Vec<String>> {
        let local_branches = self
            .git_repo
            .branches(Some(git2::BranchType::Local))
            .context("getting GitRepo branches should not error even for a blank repository")?;

        let mut branch_names = vec![];

        for iter in local_branches {
            let branch = iter?.0;
            if let Ok(name) = std::str::from_utf8(branch.name_bytes()?) {
                branch_names.push(name.to_string());
            }
        }
        Ok(branch_names)
    }

    fn get_remote_branch_names(&self) -> Result<Vec<String>> {
        let remote_branches = self
            .git_repo
            .branches(Some(git2::BranchType::Remote))
            .context("getting GitRepo branches should not error even for a blank repository")?;

        let mut branch_names = vec![];

        for iter in remote_branches {
            let branch = iter?.0;
            if let Ok(name) = std::str::from_utf8(branch.name_bytes()?) {
                branch_names.push(name.to_string());
            }
        }
        Ok(branch_names)
    }

    fn get_checked_out_branch_name(&self) -> Result<String> {
        Ok(self
            .git_repo
            .head()?
            .shorthand()
            .context("an object without a shorthand is checked out")?
            .to_string())
    }

    fn get_tip_of_branch(&self, branch_name: &str) -> Result<Sha1Hash> {
        let branch = if let Ok(branch) = self
            .git_repo
            .find_branch(branch_name, git2::BranchType::Local)
            .context(format!("failed to find local branch {branch_name}"))
        {
            branch
        } else {
            self.git_repo
                .find_branch(branch_name, git2::BranchType::Remote)
                .context(format!(
                    "failed to find local or remote branch {branch_name}"
                ))?
        };
        Ok(oid_to_sha1(&branch.into_reference().peel_to_commit()?.id()))
    }

    fn get_commit_or_tip_of_reference(&self, sha1_or_reference: &str) -> Result<Sha1Hash> {
        // Oid::from_str accepts abbreviated hex by padding it with zeros.
        // Resolve abbreviations through Git's object lookup instead.
        let oid = match Oid::from_str(sha1_or_reference) {
            Ok(oid) if sha1_or_reference.len() == 40 => {
                self.git_repo.find_commit(oid)?;
                oid
            }
            _ => self
                .git_repo
                .revparse_single(sha1_or_reference)?
                .peel_to_commit()?
                .id(),
        };
        Ok(oid_to_sha1(&oid))
    }

    fn get_root_commit(&self) -> Result<Sha1Hash> {
        let mut revwalk = self
            .git_repo
            .revwalk()
            .context("revwalk should be created from git repo")?;
        revwalk
            .push(sha1_to_oid(&self.get_head_commit()?)?)
            .context("revwalk should accept tip oid")?;
        Ok(oid_to_sha1(
            &revwalk
                .last()
                .context("revwalk from tip should be at least contain the tip oid")?
                .context("revwalk iter from branch tip should not result in an error")?,
        ))
    }

    fn does_commit_exist(&self, commit: &str) -> Result<bool> {
        if self.git_repo.find_commit(Oid::from_str(commit)?).is_ok() {
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn get_head_commit(&self) -> Result<Sha1Hash> {
        let head = self
            .git_repo
            .head()
            .context("failed to get git repo head")?;
        let oid = head.peel_to_commit()?.id();
        Ok(oid_to_sha1(&oid))
    }

    fn get_commit_parent(&self, commit: &Sha1Hash) -> Result<Sha1Hash> {
        let parent_oid = self
            .git_repo
            .find_commit(sha1_to_oid(commit)?)
            .context(format!("could not find commit {commit}"))?
            .parent_id(0)
            .context(format!("could not find parent of commit {commit}"))?;
        Ok(oid_to_sha1(&parent_oid))
    }

    fn get_merge_base(&self, a: &Sha1Hash, b: &Sha1Hash) -> Result<Sha1Hash> {
        let oid = self
            .git_repo
            .merge_base(sha1_to_oid(a)?, sha1_to_oid(b)?)
            .with_context(|| format!("failed to compute merge-base of {a} and {b}"))?;
        Ok(oid_to_sha1(&oid))
    }

    fn get_commit_message(&self, commit: &Sha1Hash) -> Result<String> {
        Ok(self
            .git_repo
            .find_commit(sha1_to_oid(commit)?)
            .context(format!("could not find commit {commit}"))?
            .message_raw()
            .context("commit message has unusual characters in (not valid utf-8)")?
            .to_string())
    }

    fn get_commit_message_summary(&self, commit: &Sha1Hash) -> Result<String> {
        Ok(self
            .git_repo
            .find_commit(sha1_to_oid(commit)?)
            .context(format!("could not find commit {commit}"))?
            .message_raw()
            .context("commit message has unusual characters in (not valid utf-8)")?
            .split('\r')
            .collect::<Vec<&str>>()[0]
            .split('\n')
            .collect::<Vec<&str>>()[0]
            .to_string()
            .trim()
            .to_string())
    }

    fn get_commit_author(&self, commit: &Sha1Hash) -> Result<Vec<String>> {
        let commit = self
            .git_repo
            .find_commit(sha1_to_oid(commit)?)
            .context(format!("could not find commit {commit}"))?;
        let sig = commit.author();
        Ok(git_sig_to_tag_vec(&sig))
    }

    fn get_commit_comitter(&self, commit: &Sha1Hash) -> Result<Vec<String>> {
        let commit = self
            .git_repo
            .find_commit(sha1_to_oid(commit)?)
            .context(format!("could not find commit {commit}"))?;
        let sig = commit.committer();
        Ok(git_sig_to_tag_vec(&sig))
    }

    fn get_commit_committer_time(&self, commit_hash: &Sha1Hash) -> Result<i64> {
        let commit = self
            .git_repo
            .find_commit(sha1_to_oid(commit_hash)?)
            .context(format!("could not find commit {commit_hash}"))?;
        let time = commit.committer().when().seconds();
        Ok(time)
    }

    fn find_best_guess_parent_commit(&self, patch_timestamp: i64) -> Result<Option<Sha1Hash>> {
        let (main_branch_name, _) = self
            .get_main_or_master_branch()
            .context("failed to get main/master branch")?;

        let mut revwalk = self
            .git_repo
            .revwalk()
            .context("failed to create revwalk")?;

        revwalk
            .push_ref(&format!("refs/heads/{}", main_branch_name))
            .context("failed to push main branch to revwalk")?;

        let mut best_commit: Option<(i64, Sha1Hash)> = None;

        for oid_result in revwalk {
            let oid = oid_result.context("failed to get oid from revwalk")?;
            let commit = self
                .git_repo
                .find_commit(oid)
                .context("failed to find commit")?;

            let committer_time = commit.committer().when().seconds();

            if committer_time < patch_timestamp
                && (best_commit.is_none() || committer_time > best_commit.as_ref().unwrap().0)
            {
                best_commit = Some((committer_time, oid_to_sha1(&oid)));
            }
        }

        Ok(best_commit.map(|(_, sha1)| sha1))
    }

    fn get_refs(&self, commit: &Sha1Hash) -> Result<Vec<String>> {
        Ok(self
            .git_repo
            .references()?
            .filter(|r| {
                if let Ok(r) = r {
                    if let Ok(ref_tip) = r.peel_to_commit() {
                        ref_tip.id().to_string().eq(&commit.to_string())
                    } else {
                        false
                    }
                } else {
                    false
                }
            })
            .map(|r| r.unwrap().shorthand().unwrap().to_string())
            .collect::<Vec<String>>())
    }

    fn make_patch_from_commit(
        &self,
        commit: &Sha1Hash,
        series_count: &Option<(u64, u64)>,
    ) -> Result<String> {
        let c = self
            .git_repo
            .find_commit(
                Oid::from_bytes(commit.as_byte_array())
                    .context(format!("failed to convert commit_id format for {}", commit))?,
            )
            .context(format!("failed to find commit {}", commit))?;
        let mut options = git2::EmailCreateOptions::default();
        // Explicitly set a/b prefixes so that the user's `diff.noprefix` git
        // config (or any other prefix override) does not affect the generated
        // patch. Patches must use standard a/b prefixes to be parseable by
        // git2::Diff::from_buffer when applying them.
        options.diff_options().old_prefix("a/")?.new_prefix("b/")?;
        if let Some((n, total)) = series_count {
            options.subject_prefix(format!("PATCH {n}/{total}"))?;
        }
        let patch = git2::Email::from_commit(&c, &mut options)
            .context(format!("failed to create patch from commit {}", commit))?;

        Ok(std::str::from_utf8(patch.as_slice())
            .context("patch content could not be converted to a utf8 string")?
            .to_owned())
    }

    fn are_commits_too_big_for_patches(&self, commits: &[Sha1Hash]) -> bool {
        commits.iter().any(|commit| {
            if let Ok(patch) = self.make_patch_from_commit(commit, &None) {
                patch.len()
                    > ((65 // max recomended patch event size specified in nip34 in kb
                // allownace for nostr event wrapper (id, pubkey, tags, sig)
                - 1) * 1024)
            } else {
                true
            }
        })
    }

    fn do_commits_contain_submodules(&self, commits: &[Sha1Hash]) -> bool {
        // libgit2 cannot apply patches that touch submodule entries (mode 160000)
        // — it crashes with SIGSEGV.  Force PR mode so the commits are pushed
        // directly rather than being sent as patch events.
        commits.iter().any(|commit| {
            self.make_patch_from_commit(commit, &None)
                .map(|patch| patch.contains(" 160000"))
                .unwrap_or(false)
        })
    }

    fn extract_commit_pgp_signature(&self, commit: &Sha1Hash) -> Result<String> {
        let oid = Oid::from_bytes(commit.as_byte_array())
            .context(format!("failed to convert commit_id format for {}", commit))?;

        let (sign, _data) = self
            .git_repo
            .extract_signature(&oid, None)
            .context("failed to extract signature - perhaps there is no signature?")?;

        Ok(std::str::from_utf8(&sign)
            .context("commit signature failed to be converted to a utf8 string")?
            .to_owned())
    }

    // including (un)staged changes and (un)tracked files
    fn has_outstanding_changes(&self) -> Result<bool> {
        let diff = self.git_repo.diff_tree_to_workdir_with_index(
            Some(&self.git_repo.head()?.peel_to_tree()?),
            Some(DiffOptions::new().include_untracked(true)),
        )?;

        Ok(diff.deltas().len().gt(&0))
    }

    fn merge_in_progress(&self) -> Result<bool> {
        // libgit2 reports `RepositoryState::Merge` while a merge is in
        // progress, which is exactly the state `git merge` leaves behind when
        // it stops on conflicts (MERGE_HEAD present, awaiting resolution).
        Ok(self.git_repo.state() == git2::RepositoryState::Merge)
    }

    // youngest first
    fn get_commits_ahead_behind(
        &self,
        base_commit: &Sha1Hash,
        latest_commit: &Sha1Hash,
    ) -> Result<(Vec<Sha1Hash>, Vec<Sha1Hash>)> {
        let base_oid = sha1_to_oid(base_commit)?;
        let latest_oid = sha1_to_oid(latest_commit)?;
        self.git_repo
            .merge_base(base_oid, latest_oid)
            .context("commits should share an ancestor")?;

        let walk_difference = |tip: Oid, hidden: Oid| -> Result<Vec<Sha1Hash>> {
            let mut revwalk = self
                .git_repo
                .revwalk()
                .context("revwalk should be created from git repo")?;
            revwalk
                .set_sorting(Sort::TOPOLOGICAL | Sort::TIME)
                .context("revwalk should accept topological time sorting")?;
            revwalk
                .push(tip)
                .context("revwalk should accept commit oid")?;
            revwalk
                .hide(hidden)
                .context("revwalk should hide the other tip and its ancestors")?;
            revwalk
                .map(|result| {
                    result
                        .map(|oid| oid_to_sha1(&oid))
                        .context("revwalk failed to reveal commit")
                })
                .collect()
        };

        Ok((
            walk_difference(latest_oid, base_oid)?,
            walk_difference(base_oid, latest_oid)?,
        ))
    }

    fn checkout(&self, ref_name: &str) -> Result<Sha1Hash> {
        let (object, reference) = self.git_repo.revparse_ext(ref_name)?;

        self.git_repo.checkout_tree(&object, None)?;

        match reference {
            // gref is an actual reference like branches or tags
            Some(gref) => self.git_repo.set_head(gref.name().unwrap()),
            // this is a commit, not a reference
            None => self.git_repo.set_head_detached(object.id()),
        }?;
        let oid = self.git_repo.head()?.peel_to_commit()?.id();

        Ok(oid_to_sha1(&oid))
    }

    fn create_branch_at_commit(&self, branch_name: &str, commit: &str) -> Result<()> {
        let branch_checkedout = self.get_checked_out_branch_name()?.eq(branch_name);
        if branch_checkedout {
            let (name, _) = self.get_main_or_master_branch()?;
            self.checkout(name)?;
        }

        self.git_repo
            .branch(
                branch_name,
                &self.git_repo.find_commit(Oid::from_str(commit)?)?,
                true,
            )
            .context("branch could not be created")?;

        if branch_checkedout {
            self.checkout(branch_name)?;
        }
        Ok(())
    }
    /* returns patches applied */
    fn apply_patch_chain(
        &self,
        branch_name: &str,
        patch_and_ancestors: Vec<nostr::prelude::Event>,
    ) -> Result<Vec<nostr::prelude::Event>> {
        let branch_tip_result = self.get_tip_of_branch(branch_name);

        // filter out existing ancestors in branch
        let mut patches_to_apply: Vec<nostr::prelude::Event> = patch_and_ancestors
            .into_iter()
            .filter(|e| {
                // When the commit tag is absent, the commit id from the mbox envelope
                // may not match the reconstructed commit's OID (e.g. GPG-signed commits).
                // In that case we conservatively include the patch for application —
                // create_commit_from_patch handles idempotency via content-addressed storage.
                let Ok(commit_id) = get_commit_id_from_patch(e) else {
                    return true;
                };
                let Ok(branch_tip) = branch_tip_result else {
                    return true;
                };
                let Ok(commit_sha1) = str_to_sha1(&commit_id) else {
                    // Commit id is not a valid SHA1 (e.g. placeholder from mbox envelope).
                    // Include conservatively.
                    return true;
                };
                !branch_tip.to_string().eq(&commit_id)
                    && !self.ancestor_of(&branch_tip, &commit_sha1).unwrap_or(false)
            })
            .collect();

        let parent_commit_id = match patches_to_apply.last() {
            Some(last_patch) => {
                crate::git_events::get_parent_commit_from_patch(last_patch, Some(self))?
            }
            None => {
                self.checkout(branch_name)
                    .context("no patches and so failed to create a proposal branch")?;
                return Ok(vec![]);
            }
        };

        // check patches can be applied
        if !self.does_commit_exist(&parent_commit_id)? {
            bail!("failed to find parent commit ({parent_commit_id}). run git pull and try again.")
        }

        // checkout branch
        self.create_branch_at_commit(branch_name, &parent_commit_id)?;
        self.checkout(branch_name)?;

        // apply commits
        patches_to_apply.reverse();

        // When optional tags are absent, the reconstructed OID of each applied patch
        // may differ from its tagged commit id (e.g. GPG-signed commits, different
        // tooling). We therefore thread the actual applied OID forward as the
        // parent override for the next patch, so the chain builds correctly
        // even when parent-commit tags are absent or point to a
        // pre-reconstruction OID.
        let mut next_parent_override: Option<String> = None;

        for patch in &patches_to_apply {
            let tag_commit_id = get_commit_id_from_patch(patch).ok();
            let applied_oid = if let Some(ref id) = tag_commit_id {
                if self.does_commit_exist(id)? && next_parent_override.is_none() {
                    // Commit already exists and we have no override from a prior
                    // reconstruction — use the existing commit directly.
                    id.clone()
                } else {
                    self.create_commit_from_patch(patch, next_parent_override.take())?
                        .to_string()
                }
            } else {
                // No commit id available at all — apply and use the resulting OID.
                self.create_commit_from_patch(patch, next_parent_override.take())?
                    .to_string()
            };
            next_parent_override = Some(applied_oid.clone());
            self.create_branch_at_commit(branch_name, &applied_oid)?;
            self.checkout(branch_name)?;
        }
        Ok(patches_to_apply)
    }
    fn create_commit_from_patch(
        &self,
        patch: &nostr::prelude::Event,
        parent_commit_id_override: Option<String>,
    ) -> Result<Oid> {
        let commit_id = get_commit_id_from_patch(patch);
        if parent_commit_id_override.is_none() {
            if let Ok(commit_id) = &commit_id {
                if self.does_commit_exist(commit_id).unwrap_or(false) {
                    return Ok(Oid::from_str(commit_id)?);
                }
            }
        }

        let parent_commit_id = if let Some(commit_id) = parent_commit_id_override.clone() {
            commit_id
        } else if let Ok(parent) = tag_value(patch, "parent-commit") {
            parent
        } else {
            let metadata = crate::mbox_parser::parse_mbox_patch(&patch.content)
                .context("failed to parse patch for timestamp")?;
            let timestamp = metadata
                .committer_timestamp
                .unwrap_or(metadata.author_timestamp);

            let best_guess = self
                .find_best_guess_parent_commit(timestamp)
                .context("failed to find best guess parent commit")?;

            match best_guess {
                Some(sha1) => sha1.to_string(),
                None => bail!(
                    "no parent-commit tag and could not determine best guess parent from patch timestamp"
                ),
            }
        };

        let parent_commit = self
            .git_repo
            .find_commit(Oid::from_str(&parent_commit_id)?)
            .context("parrent commit doesnt exist")?;
        let parent_tree = parent_commit.tree()?;

        // let mut apply_opts = git2::ApplyOptions::new();
        // apply_opts.check(false);
        let mut existing_index = self.git_repo.index()?;
        let normalized_content = normalize_diff_prefix(&patch.content);

        // libgit2's apply_to_tree does not handle submodule entries (mode 160000)
        // gracefully — it dereferences a null pointer and kills the process with
        // signal 11 (SIGSEGV) instead of returning an error.  Detect them early
        // and return an Err so the caller can skip this proposal cleanly.
        if normalized_content.contains(" 160000") {
            bail!(
                "patch contains a submodule entry (mode 160000); libgit2 cannot apply submodule pointer changes via apply_to_tree"
            );
        }

        let mut index = self.git_repo.apply_to_tree(
            &parent_tree,
            &git2::Diff::from_buffer(normalized_content.as_bytes())?,
            // Some(&mut apply_opts),
            None,
        )?;
        let tree = self
            .git_repo
            .find_tree(index.write_tree_to(&self.git_repo)?)?;

        let pgp_sig = if let Ok(pgp_sig) = tag_value(patch, "commit-pgp-sig") {
            if pgp_sig.is_empty() {
                None
            } else {
                Some(pgp_sig)
            }
        } else {
            None
        };

        let author_data =
            extract_signature_data_with_fallback(&patch.tags, "author", &patch.content)?;
        let committer_data =
            extract_signature_data_with_fallback(&patch.tags, "committer", &patch.content)?;
        let author_sig = author_data.to_signature()?;
        let committer_sig = committer_data.to_signature()?;

        let commit_buff = self.git_repo.commit_create_buffer(
            &author_sig,
            &committer_sig,
            extract_description_from_patch(patch)?.as_str(),
            &tree,
            &[&parent_commit],
        )?;

        let commit_content = commit_buff
            .as_str()
            .context("generated commit content is not valid UTF-8")?;
        let mut applied_oid = self
            .git_repo
            .commit_signed(commit_content, pgp_sig.as_deref().unwrap_or(""), None)
            .context("failed to create signed commit")?;

        // I beleive this was added to address a bug where commit author / committer
        // were identical when in a scenario when they should be different but I dont
        // think we have a test case for it. surely we should be using the
        // extract_sig_from_patch_tags outputs to address this?
        let custom_parent = if let Some(ovderride_parent) = parent_commit_id_override {
            if let Ok(tag_parent) = tag_value(patch, "parent-commit") {
                ovderride_parent != tag_parent
            } else {
                true
            }
        } else {
            false
        };
        if !custom_parent {
            if let Ok(commit_id) = &commit_id {
                if !applied_oid.to_string().eq(commit_id) {
                    let commit = self.git_repo.find_commit(applied_oid)?;
                    applied_oid = commit
                        .amend(
                            None,
                            Some(&commit.author()),
                            Some(&commit.committer()),
                            None,
                            None,
                            None,
                        )
                        .context("failed to amend commit to produce new oid")?;
                }
                // If the OID still doesn't match after the amend, accept
                // the amend result and continue. The amend always produces
                // an unsigned commit (git_commit_amend goes through
                // git_commit__create_internal, not
                // commit_create_with_signature) so any GPG sig
                // from the original is stripped — correct
                // behaviour since the reconstructed commit object differs
                // from what was originally signed. The diff is applied
                // correctly regardless. apply_patch_chain threads the actual
                // OID forward via next_parent_override so the chain remains
                // consistent.
            }
        }
        self.git_repo.set_index(&mut existing_index)?;
        Ok(applied_oid)
    }
    fn parse_starting_commits(&self, starting_commits: &str) -> Result<Vec<Sha1Hash>> {
        let revspec = self
            .git_repo
            .revparse(starting_commits)
            .context("specified value not in a valid format")?;
        if revspec.mode().is_single() {
            let (ahead, _) = self
                .get_commits_ahead_behind(
                    &oid_to_sha1(
                        &revspec
                            .from()
                            .context("failed to get starting commit from specified value")?
                            .id(),
                    ),
                    &self
                        .get_head_commit()
                        .context("failed to get head commit with gitlib2")?,
                )
                .context("specified commit is not an ancestor of current head")?;
            Ok(ahead)
        } else if revspec.mode().is_range() {
            let (ahead, _) = self
                .get_commits_ahead_behind(
                    &oid_to_sha1(
                        &revspec
                            .from()
                            .context("failed to get starting commit of range from specified value")?
                            .id(),
                    ),
                    &oid_to_sha1(
                        &revspec
                            .to()
                            .context("failed to get end of range commit from specified value")?
                            .id(),
                    ),
                )
                .context("specified commit is not an ancestor of current head")?;
            Ok(ahead)
        } else {
            bail!("specified value not in a supported format")
        }
    }

    fn ancestor_of(&self, decendant: &Sha1Hash, ancestor: &Sha1Hash) -> Result<bool> {
        if let Ok(res) = self
            .git_repo
            .graph_descendant_of(sha1_to_oid(decendant)?, sha1_to_oid(ancestor)?)
            .context("could not run graph_descendant_of in gitlib2")
        {
            Ok(res)
        } else {
            Ok(false)
        }
    }

    fn get_upstream_for_branch(&self, branch_name: &str) -> Result<Option<String>> {
        let branch = self
            .git_repo
            .find_branch(branch_name, git2::BranchType::Local)
            .context(format!("failed to find local branch {branch_name}"))?;
        let upstream = branch.upstream();
        match upstream {
            Ok(upstream_branch) => {
                let name = std::str::from_utf8(upstream_branch.name_bytes()?)
                    .ok()
                    .map(str::to_owned);
                Ok(name)
            }
            Err(_) => Ok(None),
        }
    }

    fn get_upstream_remote_for_branch(&self, branch_name: &str) -> Result<Option<String>> {
        let refname = format!("refs/heads/{branch_name}");
        match self.git_repo.branch_upstream_remote(&refname) {
            Ok(remote) => Ok(Some(
                remote
                    .as_str()
                    .context("branch upstream remote is not valid UTF-8")?
                    .to_string(),
            )),
            Err(error) if error.code() == git2::ErrorCode::NotFound => Ok(None),
            Err(error) => Err(error).context(format!(
                "failed to find configured upstream remote for local branch {branch_name}"
            )),
        }
    }

    /// setting global to None will suppliment local config with global items
    /// not in local
    fn get_git_config_item(&self, item: &str, global: Option<bool>) -> Result<Option<String>> {
        match global {
            Some(true) => Ok(config_entry_value(&open_global_config()?, item)),
            Some(false) => local_config_item(&self.git_repo, item),
            None => {
                if let Some(value) = local_config_item(&self.git_repo, item)? {
                    return Ok(Some(value));
                }
                if global_config_override().is_some() {
                    // `GIT_CONFIG_GLOBAL` replaces the global scope, and the
                    // repository's own config chain carries the $HOME / XDG
                    // files regardless, so the wider scopes have to be
                    // consulted individually rather than through that chain.
                    return Ok(config_entry_value(&open_global_config()?, item)
                        .or(get_git_config_item_system(item)?));
                }
                Ok(config_entry_value(
                    &self
                        .git_repo
                        .config()
                        .context("failed to open git config")?,
                    item,
                ))
            }
        }
    }

    fn save_git_config_item(&self, item: &str, value: &str, global: bool) -> Result<()> {
        if global {
            open_global_config()?
        } else {
            self.git_repo
                .config()
                .context("failed to open git config")?
        }
        .set_str(item, value)
        .context(format!(
            "failed to set {} git config item {}",
            if global { "global" } else { "local" },
            item
        ))?;
        Ok(())
    }

    /// returns false if item doesn't exist
    fn remove_git_config_item(&self, item: &str, global: bool) -> Result<bool> {
        if self.get_git_config_item(item, Some(global))?.is_none() {
            Ok(false)
        } else {
            if global {
                open_global_config()?
            } else {
                self.git_repo
                    .config()
                    .context("failed to open git config")?
            }
            .remove(item)
            .context("failed to remove existing git config item")?;
            Ok(true)
        }
    }

    async fn get_first_nostr_remote_when_in_ngit_binary(
        &self,
    ) -> Result<Option<(String, NostrUrlDecoded)>> {
        for remote_name in self.git_repo.remotes()?.iter().flatten() {
            if let Ok(remote_url) = self.git_repo.find_remote(remote_name)?.url() {
                if let Ok(nostr_url_decoded) =
                    NostrUrlDecoded::parse_and_resolve(remote_url, &Some(self)).await
                {
                    return Ok(Some((remote_name.to_string(), nostr_url_decoded)));
                }
            }
        }
        Ok(None)
    }
}

fn oid_to_u8_20_bytes(oid: &Oid) -> [u8; 20] {
    let b = oid.as_bytes();
    [
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13],
        b[14], b[15], b[16], b[17], b[18], b[19],
    ]
}

pub fn oid_to_shorthand_string(oid: Oid) -> Result<String> {
    let binding = oid.to_string();
    let b = binding.as_bytes();
    String::from_utf8(vec![b[0], b[1], b[2], b[3], b[4], b[5], b[6]])
        .context("oid should always start with 7 u8 btyes of utf8")
}

// fn oid_to_sha1_string(oid: Oid) -> Result<String> {
//     let b = oid.as_bytes();
//     String::from_utf8(vec![
//         b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10],
// b[11], b[12], b[13],         b[14], b[15], b[16], b[17], b[18], b[19],
//     ])
//     .context("oid should contain 20 u8 btyes of utf8")
// }

// git2 Oid object to Sha1Hash
pub fn oid_to_sha1(oid: &Oid) -> Sha1Hash {
    Sha1Hash::from_byte_array(oid_to_u8_20_bytes(oid))
}

/// `Sha1Hash` to git2 `Oid` object
pub fn sha1_to_oid(hash: &Sha1Hash) -> Result<Oid> {
    Oid::from_bytes(hash.as_byte_array()).context("Sha1Hash bytes failed to produce a valid Oid")
}

pub fn str_to_sha1(s: &str) -> Result<Sha1Hash> {
    Ok(oid_to_sha1(
        &Oid::from_str(s).context("string is not a sha1 hash")?,
    ))
}

fn git_sig_to_tag_vec(sig: &git2::Signature) -> Vec<String> {
    vec![
        sig.name().unwrap_or("").to_string(),
        sig.email().unwrap_or("").to_string(),
        format!("{}", sig.when().seconds()),
        format!("{}", sig.when().offset_minutes()),
    ]
}

struct SignatureData {
    name: String,
    email: String,
    timestamp: i64,
    offset_minutes: i32,
}

fn extract_signature_data_from_tags(tags: &Tags, tag_name: &str) -> Result<SignatureData> {
    let v = tags
        .iter()
        .find(|t| !t.as_slice().is_empty() && t.as_slice()[0].eq(tag_name))
        .context(format!("tag '{tag_name}' not present in patch"))?
        .as_slice();
    if v.len() != 5 {
        bail!("tag '{tag_name}' is incorrectly formatted")
    }
    Ok(SignatureData {
        name: v[1].clone(),
        email: v[2].clone(),
        timestamp: v[3].parse().context("tag time is incorrectly formatted")?,
        offset_minutes: v[4]
            .parse()
            .context("tag time offset is incorrectly formatted")?,
    })
}

fn extract_signature_data_with_fallback(
    tags: &Tags,
    tag_name: &str,
    patch_content: &str,
) -> Result<SignatureData> {
    if let Ok(data) = extract_signature_data_from_tags(tags, tag_name) {
        return Ok(data);
    }

    let metadata = crate::mbox_parser::parse_mbox_patch(patch_content)
        .context("failed to parse patch content for fallback metadata")?;

    if tag_name == "author" {
        Ok(SignatureData {
            name: metadata.author_name,
            email: metadata.author_email,
            timestamp: metadata.author_timestamp,
            offset_minutes: metadata.author_offset_minutes,
        })
    } else if tag_name == "committer" {
        let timestamp = metadata
            .committer_timestamp
            .unwrap_or(metadata.author_timestamp);
        Ok(SignatureData {
            name: metadata.author_name,
            email: metadata.author_email,
            timestamp,
            offset_minutes: metadata.author_offset_minutes,
        })
    } else {
        bail!("unknown tag name for signature extraction: {}", tag_name)
    }
}

impl SignatureData {
    fn to_signature(&self) -> Result<git2::Signature<'_>> {
        git2::Signature::new(
            &self.name,
            &self.email,
            &git2::Time::new(self.timestamp, self.offset_minutes),
        )
        .context("failed to create git signature")
    }
}

/// Normalize a patch that uses no-prefix diff format (produced by libgit2 with
/// `--no-prefix`, e.g. `diff --git src/foo.rs src/foo.rs`) to the standard
/// `a/`/`b/` prefix format that `git2::Diff::from_buffer` requires.
///
/// If the patch already uses standard prefixes this function is a no-op.
fn normalize_diff_prefix(content: &str) -> String {
    // Detect whether any diff header is missing the a/b prefix.
    // A standard header looks like: diff --git a/<path> b/<path>
    // A no-prefix header looks like: diff --git <path> <path>
    let needs_normalization = content
        .lines()
        .filter(|l| l.starts_with("diff --git "))
        .any(|l| {
            let rest = &l["diff --git ".len()..];
            !rest.starts_with("a/")
        });

    if !needs_normalization {
        return content.to_string();
    }

    let mut out = String::with_capacity(content.len() + 64);
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            // rest is "<old-path> <new-path>". For paths without spaces the
            // split is unambiguous. For paths with spaces we rely on the fact
            // that old == new for renames-in-place; we find the midpoint by
            // trying each space as a split and checking old == new.
            let (old, new) = split_diff_git_paths(rest);
            out.push_str("diff --git a/");
            out.push_str(old);
            out.push_str(" b/");
            out.push_str(new);
        } else if let Some(rest) = line.strip_prefix("--- ") {
            if rest == "/dev/null" {
                out.push_str(line);
            } else {
                out.push_str("--- a/");
                out.push_str(rest);
            }
        } else if let Some(rest) = line.strip_prefix("+++ ") {
            if rest == "/dev/null" {
                out.push_str(line);
            } else {
                out.push_str("+++ b/");
                out.push_str(rest);
            }
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    // Preserve trailing newline behaviour of the original.
    if !content.ends_with('\n') && out.ends_with('\n') {
        out.pop();
    }
    out
}

/// Split the path portion of a `diff --git <old> <new>` line into (old, new).
///
/// For paths without spaces this is trivial. For paths with spaces we try each
/// space as a candidate split point and return the first one where the two
/// halves are equal (which is always the case for non-rename patches). If no
/// equal split is found we fall back to splitting at the first space.
fn split_diff_git_paths(rest: &str) -> (&str, &str) {
    // Fast path: no spaces → split at the single space
    if let Some(pos) = rest.find(' ') {
        let (old, new_with_space) = rest.split_at(pos);
        let new = &new_with_space[1..];
        if !old.contains(' ') {
            return (old, new);
        }
        // Paths contain spaces: try each space as a split point.
        let bytes = rest.as_bytes();
        for (i, &b) in bytes.iter().enumerate() {
            if b == b' ' {
                let candidate_old = &rest[..i];
                let candidate_new = &rest[i + 1..];
                if candidate_old == candidate_new {
                    return (candidate_old, candidate_new);
                }
            }
        }
        // Fallback: split at first space
        (old, new)
    } else {
        // No space at all — malformed, return as-is
        (rest, rest)
    }
}

fn extract_description_from_patch(patch: &nostr::prelude::Event) -> Result<String> {
    if let Ok(desc) = tag_value(patch, "description") {
        return Ok(desc);
    }

    crate::mbox_parser::extract_description_from_patch(&patch.content)
        .context("failed to extract description from patch content")
}

pub fn get_git_config_item(git_repo: &Option<&Repo>, item: &str) -> Result<Option<String>> {
    if let Some(git_repo) = git_repo {
        git_repo.get_git_config_item(item, Some(false))
    } else {
        Ok(config_entry_value(&open_global_config()?, item))
    }
}

/// Read an item from the global Git-config scope in the current repository
/// context, so conditional includes such as `includeIf.gitdir` are applied.
pub(crate) fn get_git_config_item_global(
    git_repo: &Option<&Repo>,
    item: &str,
) -> Result<Option<String>> {
    for config in open_global_configs_for_repo(git_repo)? {
        if let Some(value) = config_entry_value(&config, item) {
            return Ok(Some(value));
        }
    }
    Ok(None)
}

/// Read a config item from the system-level git config only (e.g.
/// /etc/gitconfig).
pub fn get_git_config_item_system(item: &str) -> Result<Option<String>> {
    if system_config_suppressed() {
        return Ok(None);
    }
    if let Some(path) = config_env_path(SYSTEM_CONFIG_ENV) {
        return Ok(config_entry_value(&open_config_file(&path)?, item));
    }
    let config = git2::Config::open_default().context("failed to open git config")?;
    Ok(config
        .open_level(git2::ConfigLevel::System)
        .ok()
        .and_then(|system| config_entry_value(&system, item)))
}

pub fn save_git_config_item(git_repo: &Option<&Repo>, item: &str, value: &str) -> Result<()> {
    if let Some(git_repo) = git_repo {
        git_repo.save_git_config_item(item, value, false)
    } else {
        open_global_config()?
            .set_str(item, value)
            .context(format!("failed to set global git config item {item}"))
    }
}

pub fn remove_git_config_item(git_repo: &Option<&Repo>, item: &str) -> Result<bool> {
    if let Some(git_repo) = git_repo {
        git_repo.remove_git_config_item(item, false)
    } else if get_git_config_item(&None, item)?.is_none() {
        Ok(false)
    } else {
        open_global_config()?
            .remove(item)
            .context(format!("failed to remove existing git config item {item}"))?;
        Ok(true)
    }
}

/// Git's overrides for the config scopes outside the repository, honoured
/// since git 2.32.
const GLOBAL_CONFIG_ENV: &str = "GIT_CONFIG_GLOBAL";
const SYSTEM_CONFIG_ENV: &str = "GIT_CONFIG_SYSTEM";
const NO_SYSTEM_CONFIG_ENV: &str = "GIT_CONFIG_NOSYSTEM";

/// libgit2 applies those overrides only to repositories opened with
/// `GIT_REPOSITORY_OPEN_FROM_ENV` — which `git2::Repository::discover`, and
/// therefore [`Repo::discover`], does not use — and
/// `git_config_open_default()` ignores them outright. ngit resolves them
/// itself so that redirecting the global config actually redirects it:
/// otherwise a caller who sets `GIT_CONFIG_GLOBAL` (a test harness, a
/// sandbox, a scripted environment) still has their real `~/.gitconfig`
/// read, rewritten, and logged out of.
fn config_env_path(variable: &str) -> Option<PathBuf> {
    std::env::var_os(variable)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn global_config_override() -> Option<PathBuf> {
    config_env_path(GLOBAL_CONFIG_ENV)
}

fn system_config_suppressed() -> bool {
    no_system_config(std::env::var(NO_SYSTEM_CONFIG_ENV).ok().as_deref())
}

/// `GIT_CONFIG_NOSYSTEM` uses git's boolean spellings; anything git would
/// reject as a boolean is treated as unset, matching `git_config_parse_bool`
/// leniency for the values users actually write.
fn no_system_config(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Open the global config scope for reading or writing, honouring
/// `GIT_CONFIG_GLOBAL`.
pub fn open_global_config() -> Result<git2::Config> {
    match global_config_override() {
        Some(path) => open_config_file(&path),
        None => git2::Config::open_default()
            .context("failed to open git config")?
            .open_global()
            .context("failed to open global git config"),
    }
}

/// Pick Git's preferred user file for a new login or a global signer alias.
pub(crate) fn global_account_write_config() -> Result<git2::Config> {
    if let Some(path) = global_config_override() {
        return open_config_file(&path);
    }
    // Git writes ~/.gitconfig when both user files exist. libgit2's
    // open_global prefers XDG, so use it only when ~/.gitconfig is absent.
    match git2::Config::find_global() {
        Ok(path) => open_config_file(&path),
        Err(error) if error.code() == git2::ErrorCode::NotFound => open_global_config(),
        Err(error) => Err(error).context("failed to locate global git config"),
    }
}

/// Open Git's user config scopes in read precedence order.
///
/// A repository-owned config evaluates path-sensitive conditional includes.
/// When `GIT_CONFIG_GLOBAL` redirects the global file, reopen the repository
/// with libgit2's environment-aware flag so the override and the repository
/// context are both preserved. Writes continue to use [`open_global_config`]
/// because they must target the configured global file itself, not one of its
/// includes.
pub(crate) fn open_global_configs_for_repo(git_repo: &Option<&Repo>) -> Result<Vec<git2::Config>> {
    let config = match (git_repo, global_config_override()) {
        (None, Some(path)) => return Ok(vec![open_config_file(&path)?]),
        (None, None) => git2::Config::open_default().context("failed to open git config")?,
        (Some(repo), None) => repo
            .git_repo
            .config()
            .context("failed to open git config")?,
        (Some(repo), Some(_)) => git2::Repository::open_ext(
            repo.git_repo.path(),
            git2::RepositoryOpenFlags::FROM_ENV,
            &[] as &[&std::ffi::OsStr],
        )
        .context("failed to reopen git repository with environment overrides")?
        .config()
        .context("failed to open git config")?,
    };

    let mut user_configs = Vec::with_capacity(2);
    for level in [git2::ConfigLevel::Global, git2::ConfigLevel::XDG] {
        match config.open_level(level) {
            Ok(config) => user_configs.push(config),
            Err(error) if error.code() == git2::ErrorCode::NotFound => {}
            Err(error) => return Err(error).context("failed to open user-level git config"),
        }
    }
    if user_configs.is_empty() {
        user_configs.push(open_global_config()?);
    }
    Ok(user_configs)
}

/// A config instance backed by exactly one file. A missing file is not an
/// error — it is created on the first write, as git does.
fn open_config_file(path: &Path) -> Result<git2::Config> {
    git2::Config::open(path)
        .with_context(|| format!("failed to open git config file {}", path.display()))
}

fn config_entry_value(config: &git2::Config, item: &str) -> Option<String> {
    config
        .get_entry(item)
        .ok()
        .and_then(|entry| entry.value().ok().map(str::to_string))
}

/// Value of `item` as set in the repository's own config file, ignoring every
/// wider scope the repository config chain also carries.
fn local_config_item(git_repo: &git2::Repository, item: &str) -> Result<Option<String>> {
    let config = git_repo.config().context("failed to open git config")?;
    let value = match config.get_entry(item) {
        Ok(entry) if entry.level() == git2::ConfigLevel::Local => {
            entry.value().ok().map(str::to_string)
        }
        _ => None,
    };
    Ok(value)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use nostr::prelude::Tag;

    use super::*;
    use crate::git::test_helpers::{GitTestRepo, generate_repo_ref_event, joe_signature};

    #[test]
    fn reads_branches_from_reftable() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = git2::Repository::init_opts(
            dir.path(),
            git2::RepositoryInitOptions::new()
                .ref_format(git2::RefFormat::Reftable)
                .initial_head("main")?,
        )?;
        let sig = joe_signature();
        let tree = repo.find_tree(repo.treebuilder(None)?.write()?)?;
        let id = repo.commit(Some("HEAD"), &sig, &sig, "initial", &tree, &[])?;
        let reopened = Repo::from_path(&dir.path().to_path_buf())?;
        assert_eq!(reopened.get_local_branch_names()?, ["main"]);
        assert_eq!(reopened.get_head_commit()?, oid_to_sha1(&id));
        Ok(())
    }

    #[test]
    fn rejects_sha256_repositories_before_converting_commit_ids() -> Result<()> {
        let dir = tempfile::tempdir()?;
        git2::Repository::init_opts(
            dir.path(),
            git2::RepositoryInitOptions::new().object_format(git2::ObjectFormat::Sha256),
        )?;
        let err = Repo::from_path(&dir.path().to_path_buf())
            .err()
            .expect("unsupported repository");
        assert!(err.to_string().contains("SHA-1"));
        Ok(())
    }

    #[test]
    fn commit_references_resolve_abbreviated_ids_and_reject_non_commits() -> Result<()> {
        let fixture = GitTestRepo::default();
        let tip = fixture.populate()?;
        let repo = Repo::from_path(&fixture.dir)?;
        let hex = tip.to_string();
        for reference in [&hex[..8], &hex[..12], &hex, "HEAD", "main"] {
            assert_eq!(
                repo.get_commit_or_tip_of_reference(reference)?,
                oid_to_sha1(&tip)
            );
        }
        let blob = fixture.git_repo.blob(b"not a commit")?.to_string();
        for reference in [&blob[..8], &blob, "#00000000", "missing-reference"] {
            assert!(repo.get_commit_or_tip_of_reference(reference).is_err());
        }
        Ok(())
    }

    #[test]
    fn remote_helper_path_supports_worktrees_and_bare_repositories() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let worktree_path = temp.path().join("worktree");
        let worktree = git2::Repository::init(&worktree_path)?;
        let worktree_repo = Repo { git_repo: worktree };
        assert_eq!(worktree_repo.workdir_or_git_dir(), worktree_path.as_path());

        let bare_path = temp.path().join("bare.git");
        let bare = git2::Repository::init_bare(&bare_path)?;
        let bare_repo = Repo { git_repo: bare };
        assert_eq!(bare_repo.workdir_or_git_dir(), bare_path.as_path());
        assert!(bare_repo.get_path().is_err());
        assert!(Repo::from_path(&bare_path)?.git_repo.is_bare());
        Ok(())
    }

    mod normalize_diff_prefix {
        use super::*;

        #[test]
        fn no_op_when_already_prefixed() {
            let patch = "\
diff --git a/src/foo.rs b/src/foo.rs\n\
index ce01362..a21e91c 100644\n\
--- a/src/foo.rs\n\
+++ b/src/foo.rs\n\
@@ -1 +1 @@\n\
-hello\n\
+world\n";
            assert_eq!(normalize_diff_prefix(patch), patch);
        }

        #[test]
        fn adds_prefix_to_no_prefix_diff() {
            let patch_no_prefix = "\
diff --git src/foo.rs src/foo.rs\n\
index ce01362..a21e91c 100644\n\
--- src/foo.rs\n\
+++ src/foo.rs\n\
@@ -1 +1 @@\n\
-hello\n\
+world\n";
            let expected = "\
diff --git a/src/foo.rs b/src/foo.rs\n\
index ce01362..a21e91c 100644\n\
--- a/src/foo.rs\n\
+++ b/src/foo.rs\n\
@@ -1 +1 @@\n\
-hello\n\
+world\n";
            assert_eq!(normalize_diff_prefix(patch_no_prefix), expected);
        }

        #[test]
        fn preserves_dev_null_for_new_file() {
            let patch_no_prefix = "\
diff --git src/new.rs src/new.rs\n\
new file mode 100644\n\
index 0000000..a21e91c\n\
--- /dev/null\n\
+++ src/new.rs\n\
@@ -0,0 +1 @@\n\
+hello\n";
            let expected = "\
diff --git a/src/new.rs b/src/new.rs\n\
new file mode 100644\n\
index 0000000..a21e91c\n\
--- /dev/null\n\
+++ b/src/new.rs\n\
@@ -0,0 +1 @@\n\
+hello\n";
            assert_eq!(normalize_diff_prefix(patch_no_prefix), expected);
        }

        #[test]
        fn preserves_dev_null_for_deleted_file() {
            let patch_no_prefix = "\
diff --git src/old.rs src/old.rs\n\
deleted file mode 100644\n\
index a21e91c..0000000\n\
--- src/old.rs\n\
+++ /dev/null\n\
@@ -1 +0,0 @@\n\
-hello\n";
            let expected = "\
diff --git a/src/old.rs b/src/old.rs\n\
deleted file mode 100644\n\
index a21e91c..0000000\n\
--- a/src/old.rs\n\
+++ /dev/null\n\
@@ -1 +0,0 @@\n\
-hello\n";
            assert_eq!(normalize_diff_prefix(patch_no_prefix), expected);
        }

        #[test]
        fn handles_multiple_files() {
            let patch_no_prefix = "\
diff --git src/foo.rs src/foo.rs\n\
index ce01362..a21e91c 100644\n\
--- src/foo.rs\n\
+++ src/foo.rs\n\
@@ -1 +1 @@\n\
-hello\n\
+world\n\
diff --git src/bar.rs src/bar.rs\n\
index 1234567..abcdef0 100644\n\
--- src/bar.rs\n\
+++ src/bar.rs\n\
@@ -1 +1 @@\n\
-foo\n\
+baz\n";
            let expected = "\
diff --git a/src/foo.rs b/src/foo.rs\n\
index ce01362..a21e91c 100644\n\
--- a/src/foo.rs\n\
+++ b/src/foo.rs\n\
@@ -1 +1 @@\n\
-hello\n\
+world\n\
diff --git a/src/bar.rs b/src/bar.rs\n\
index 1234567..abcdef0 100644\n\
--- a/src/bar.rs\n\
+++ b/src/bar.rs\n\
@@ -1 +1 @@\n\
-foo\n\
+baz\n";
            assert_eq!(normalize_diff_prefix(patch_no_prefix), expected);
        }

        #[test]
        fn libgit2_can_parse_normalized_no_prefix_diff() {
            // Verify that after normalization, git2::Diff::from_buffer succeeds
            let patch_no_prefix = "\
diff --git src/foo.rs src/foo.rs\n\
index ce01362..a21e91c 100644\n\
--- src/foo.rs\n\
+++ src/foo.rs\n\
@@ -1 +1 @@\n\
-hello\n\
+world\n";
            let normalized = normalize_diff_prefix(patch_no_prefix);
            let result = git2::Diff::from_buffer(normalized.as_bytes());
            assert!(
                result.is_ok(),
                "libgit2 failed to parse normalized diff: {:?}",
                result.err()
            );
            assert_eq!(result.unwrap().deltas().count(), 1);
        }
    }

    mod git_config_item_local {
        use super::*;

        #[test]
        fn save_git_config_item_returns_ok() -> Result<()> {
            let test_repo = GitTestRepo::default();
            let git_repo = Repo::from_path(&test_repo.dir)?;
            git_repo.save_git_config_item("test.item", "testvalue", false)?;
            Ok(())
        }

        #[test]
        fn get_git_config_item_returns_item_just_saved() -> Result<()> {
            let test_repo = GitTestRepo::default();
            let git_repo = Repo::from_path(&test_repo.dir)?;
            git_repo.save_git_config_item("test.item", "testvalue", false)?;
            assert_eq!(
                git_repo
                    .get_git_config_item("test.item", Some(false))?
                    .unwrap(),
                "testvalue",
            );
            Ok(())
        }

        #[test]
        fn get_git_config_item_returns_none_if_not_present() -> Result<()> {
            let test_repo = GitTestRepo::default();
            let git_repo = Repo::from_path(&test_repo.dir)?;
            assert_eq!(
                git_repo.get_git_config_item("test.item", Some(false))?,
                None
            );
            Ok(())
        }

        #[test]
        fn get_git_config_item_empty_string_returns_empty_string_instead_of_none() -> Result<()> {
            let test_repo = GitTestRepo::default();
            let git_repo = Repo::from_path(&test_repo.dir)?;
            git_repo.save_git_config_item("test.item", "", false)?;
            assert_eq!(
                git_repo.get_git_config_item("test.item", Some(false))?,
                Some("".to_string()),
            );
            Ok(())
        }

        #[test]
        fn remove_local_git_config_item() -> Result<()> {
            let test_repo = GitTestRepo::default();
            let git_repo = Repo::from_path(&test_repo.dir)?;
            git_repo.save_git_config_item("test.item", "testvalue", false)?;
            assert!(git_repo.remove_git_config_item("test.item", false)?);
            assert_eq!(
                git_repo.get_git_config_item("test.item", Some(false))?,
                None,
            );
            Ok(())
        }

        #[test]
        fn remove_git_config_item_returns_false_if_item_wasnt_set() -> Result<()> {
            let test_repo = GitTestRepo::default();
            let git_repo = Repo::from_path(&test_repo.dir)?;
            assert!(!(git_repo.remove_git_config_item("test.item", false)?));
            Ok(())
        }
    }

    /// The scopes outside the repository. ngit resolves git's
    /// `GIT_CONFIG_*` overrides itself because libgit2 does not apply them
    /// to `git_config_open_default()` or to repositories opened without
    /// `GIT_REPOSITORY_OPEN_FROM_ENV`. The env-driven selection is covered
    /// end-to-end by `tests/account_global_config_scope.rs`; these cover
    /// the pieces that can be exercised without mutating the test
    /// process's environment.
    mod git_config_wider_scopes {
        use super::*;

        #[test]
        fn single_file_config_round_trips_and_tolerates_a_missing_file() -> Result<()> {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("gitconfig");

            // A redirected global config that has never been written to is
            // an empty scope, not an error — git creates it on first write.
            assert_eq!(
                config_entry_value(&open_config_file(&path)?, "test.item"),
                None
            );

            open_config_file(&path)?.set_str("test.item", "testvalue")?;
            assert_eq!(
                config_entry_value(&open_config_file(&path)?, "test.item"),
                Some("testvalue".to_string()),
            );
            assert!(path.exists(), "the write created the file");
            Ok(())
        }

        #[test]
        fn local_scope_lookup_ignores_an_entry_from_a_wider_scope() -> Result<()> {
            let dir = tempfile::tempdir()?;
            let wider = dir.path().join("gitconfig");
            open_config_file(&wider)?.set_str("test.item", "from-wider-scope")?;

            let test_repo = GitTestRepo::default();
            let git_repo = Repo::from_path(&test_repo.dir)?;
            // `force` replaces whatever the invoking user happens to have at
            // the global level, so the assertion below does not depend on
            // the machine running the test.
            git_repo
                .git_repo
                .config()?
                .add_file(&wider, git2::ConfigLevel::Global, true)?;

            assert_eq!(
                git_repo.get_git_config_item("test.item", Some(false))?,
                None
            );
            Ok(())
        }

        #[test]
        fn no_system_config_accepts_gits_boolean_spellings() {
            for value in ["1", "true", "TRUE", "yes", "on", " true "] {
                assert!(no_system_config(Some(value)), "{value} should suppress");
            }
            for value in ["0", "false", "no", "off", ""] {
                assert!(
                    !no_system_config(Some(value)),
                    "{value} should not suppress"
                );
            }
            assert!(!no_system_config(None));
        }
    }

    #[test]
    fn get_commit_parent() -> Result<()> {
        let test_repo = GitTestRepo::default();
        let parent_oid = test_repo.populate()?;
        std::fs::write(test_repo.dir.join("t100.md"), "some content")?;
        let child_oid = test_repo.stage_and_commit("add t100.md")?;

        let git_repo = Repo::from_path(&test_repo.dir)?;

        assert_eq!(
            // Sha1Hash::from_byte_array("bla".to_string().as_bytes()),
            oid_to_sha1(&parent_oid),
            git_repo.get_commit_parent(&oid_to_sha1(&child_oid))?,
        );
        Ok(())
    }

    mod get_commit_message {
        use super::*;
        fn run(message: &str) -> Result<()> {
            let test_repo = GitTestRepo::default();
            test_repo.populate()?;
            std::fs::write(test_repo.dir.join("t100.md"), "some content")?;
            let oid = test_repo.stage_and_commit(message)?;

            let git_repo = Repo::from_path(&test_repo.dir)?;

            assert_eq!(message, git_repo.get_commit_message(&oid_to_sha1(&oid))?,);
            Ok(())
        }
        #[test]
        fn one_liner() -> Result<()> {
            run("add t100.md")
        }

        #[test]
        fn multiline() -> Result<()> {
            run("add t100.md\r\nanother line\r\nthird line")
        }

        #[test]
        fn trailing_newlines() -> Result<()> {
            run("add t100.md\r\n\r\n\r\n\r\n\r\n\r\n")
        }

        #[test]
        fn unicode_characters() -> Result<()> {
            run("add t100.md ❤️")
        }
    }

    mod get_commit_message_summary {
        use super::*;
        fn run(message: &str, summary: &str) -> Result<()> {
            let test_repo = GitTestRepo::default();
            test_repo.populate()?;
            std::fs::write(test_repo.dir.join("t100.md"), "some content")?;
            let oid = test_repo.stage_and_commit(message)?;

            let git_repo = Repo::from_path(&test_repo.dir)?;

            assert_eq!(
                summary,
                git_repo.get_commit_message_summary(&oid_to_sha1(&oid))?,
            );
            Ok(())
        }
        #[test]
        fn one_liner() -> Result<()> {
            run("add t100.md", "add t100.md")
        }

        #[test]
        fn multiline() -> Result<()> {
            run("add t100.md\r\nanother line\r\nthird line", "add t100.md")
        }

        #[test]
        fn trailing_newlines() -> Result<()> {
            run("add t100.md\r\n\r\n\r\n\r\n\r\n\r\n", "add t100.md")
        }

        #[test]
        fn unicode_characters() -> Result<()> {
            run("add t100.md ❤️", "add t100.md ❤️")
        }
    }

    mod get_commit_author {
        use super::*;

        static NAME: &str = "carole";
        static EMAIL: &str = "carole@pm.me";

        fn prep(time: &git2::Time) -> Result<Vec<String>> {
            let test_repo = GitTestRepo::default();
            test_repo.populate()?;
            fs::write(test_repo.dir.join("x1.md"), "some content")?;
            let oid = test_repo.stage_and_commit_custom_signature(
                "add x1.md",
                Some(&git2::Signature::new(NAME, EMAIL, time)?),
                None,
            )?;

            let git_repo = Repo::from_path(&test_repo.dir)?;
            git_repo.get_commit_author(&oid_to_sha1(&oid))
        }

        #[test]
        fn name() -> Result<()> {
            let res = prep(&git2::Time::new(5000, 0))?;
            assert_eq!(NAME, res[0]);
            Ok(())
        }

        #[test]
        fn email() -> Result<()> {
            let res = prep(&git2::Time::new(5000, 0))?;
            assert_eq!(EMAIL, res[1]);
            Ok(())
        }

        mod time {
            use super::*;

            #[test]
            fn no_offset() -> Result<()> {
                let res = prep(&git2::Time::new(5000, 0))?;
                assert_eq!("5000", res[2]);
                assert_eq!("0", res[3]);
                Ok(())
            }
            #[test]
            fn positive_offset() -> Result<()> {
                let res = prep(&git2::Time::new(5000, 300))?;
                assert_eq!("5000", res[2]);
                assert_eq!("300", res[3]);
                Ok(())
            }
            #[test]
            fn negative_offset() -> Result<()> {
                let res = prep(&git2::Time::new(5000, -300))?;
                assert_eq!("5000", res[2]);
                assert_eq!("-300", res[3]);
                Ok(())
            }
        }

        mod extract_signature_data_from_tags {
            use super::*;

            fn test(time: git2::Time) -> Result<()> {
                let data = extract_signature_data_from_tags(
                    &Tags::from_list(vec![
                        Tag::parse([vec!["author".to_string()], prep(&time)?].concat())
                            .expect("valid author tag"),
                    ]),
                    "author",
                )?;
                let sig = data.to_signature()?;
                assert_eq!(
                    sig.to_string(),
                    git2::Signature::new(NAME, EMAIL, &time)?.to_string(),
                );
                Ok(())
            }

            #[test]
            fn no_offset() -> Result<()> {
                test(git2::Time::new(5000, 0))
            }

            #[test]
            fn positive_offset() -> Result<()> {
                test(git2::Time::new(5000, 300))
            }

            #[test]
            fn negative_offset() -> Result<()> {
                test(git2::Time::new(5000, -300))
            }
        }
    }

    mod get_commit_comitter {
        use super::*;

        static NAME: &str = "carole";
        static EMAIL: &str = "carole@pm.me";

        fn prep(time: &git2::Time) -> Result<Vec<String>> {
            let test_repo = GitTestRepo::default();
            test_repo.populate()?;
            fs::write(test_repo.dir.join("x1.md"), "some content")?;
            let oid = test_repo.stage_and_commit_custom_signature(
                "add x1.md",
                None,
                Some(&git2::Signature::new(NAME, EMAIL, time)?),
            )?;

            let git_repo = Repo::from_path(&test_repo.dir)?;
            git_repo.get_commit_comitter(&oid_to_sha1(&oid))
        }

        #[test]
        fn name() -> Result<()> {
            let res = prep(&git2::Time::new(5000, 0))?;
            assert_eq!(NAME, res[0]);
            Ok(())
        }

        #[test]
        fn email() -> Result<()> {
            let res = prep(&git2::Time::new(5000, 0))?;
            assert_eq!(EMAIL, res[1]);
            Ok(())
        }
    }

    mod does_commit_exist {
        use super::*;

        #[test]
        fn existing_commits_results_in_true() -> Result<()> {
            let test_repo = GitTestRepo::default();
            test_repo.populate()?;
            let git_repo = Repo::from_path(&test_repo.dir)?;

            assert!(git_repo.does_commit_exist("431b84edc0d2fa118d63faa3c2db9c73d630a5ae")?);
            Ok(())
        }

        #[test]
        fn correctly_formatted_hash_that_doesnt_correspond_to_an_existing_commit_results_in_false()
        -> Result<()> {
            let test_repo = GitTestRepo::default();
            test_repo.populate()?;
            let git_repo = Repo::from_path(&test_repo.dir)?;

            assert!(!git_repo.does_commit_exist("000004edc0d2fa118d63faa3c2db9c73d630a5ae")?);
            Ok(())
        }

        #[test]
        fn incorrectly_formatted_hash_that_doesnt_correspond_to_an_existing_commit_results_in_error()
        -> Result<()> {
            let test_repo = GitTestRepo::default();
            test_repo.populate()?;
            let git_repo = Repo::from_path(&test_repo.dir)?;

            assert!(git_repo.does_commit_exist("00").is_ok());
            Ok(())
        }
    }

    mod make_patch_from_commit {
        use super::*;
        #[test]
        fn simple_patch_matches_string() -> Result<()> {
            let test_repo = GitTestRepo::default();
            let oid = test_repo.populate()?;

            let git_repo = Repo::from_path(&test_repo.dir)?;
            let (major, minor, patch) = git2::Version::get().libgit2_version();

            assert_eq!(
                format!(
                    "\
                From 431b84edc0d2fa118d63faa3c2db9c73d630a5ae Mon Sep 17 00:00:00 2001\n\
                From: Joe Bloggs <joe.bloggs@pm.me>\n\
                Date: Thu, 1 Jan 1970 00:00:00 +0000\n\
                Subject: [PATCH] add t2.md\n\
                \n\
                ---\n \
                t2.md | 1 +\n \
                1 file changed, 1 insertion(+)\n \
                create mode 100644 t2.md\n\
                \n\
                diff --git a/t2.md b/t2.md\n\
                new file mode 100644\n\
                index 0000000..a66525d\n\
                --- /dev/null\n\
                +++ b/t2.md\n\
                @@ -0,0 +1 @@\n\
                +some content1\n\\ \
                No newline at end of file\n\
                --\n\
                libgit2 {major}.{minor}.{patch}\n\
                \n\
                "
                ),
                git_repo.make_patch_from_commit(&oid_to_sha1(&oid), &None)?,
            );
            Ok(())
        }

        #[test]
        fn series_count() -> Result<()> {
            let test_repo = GitTestRepo::default();
            let oid = test_repo.populate()?;

            let git_repo = Repo::from_path(&test_repo.dir)?;
            let (major, minor, patch) = git2::Version::get().libgit2_version();

            assert_eq!(
                format!(
                    "\
                From 431b84edc0d2fa118d63faa3c2db9c73d630a5ae Mon Sep 17 00:00:00 2001\n\
                From: Joe Bloggs <joe.bloggs@pm.me>\n\
                Date: Thu, 1 Jan 1970 00:00:00 +0000\n\
                Subject: [PATCH 3/5] add t2.md\n\
                \n\
                ---\n \
                t2.md | 1 +\n \
                1 file changed, 1 insertion(+)\n \
                create mode 100644 t2.md\n\
                \n\
                diff --git a/t2.md b/t2.md\n\
                new file mode 100644\n\
                index 0000000..a66525d\n\
                --- /dev/null\n\
                +++ b/t2.md\n\
                @@ -0,0 +1 @@\n\
                +some content1\n\\ \
                No newline at end of file\n\
                --\n\
                libgit2 {major}.{minor}.{patch}\n\
                \n\
                "
                ),
                git_repo.make_patch_from_commit(&oid_to_sha1(&oid), &Some((3, 5)))?,
            );
            Ok(())
        }
    }

    mod get_main_or_master_branch {

        use super::*;

        #[test]
        fn return_origin_main_if_exists() -> Result<()> {
            let test_origin_repo = GitTestRepo::new("main")?;
            let main_origin_oid = test_origin_repo.populate()?;

            let test_repo = GitTestRepo::new("main")?;
            test_repo.populate()?;
            test_repo.add_remote("origin", test_origin_repo.dir.to_str().unwrap())?;
            test_repo
                .git_repo
                .find_remote("origin")?
                .fetch(&["main"], None, None)?;

            std::fs::write(test_repo.dir.join("t3.md"), "some content")?;
            test_repo.stage_and_commit("add t3.md")?;

            let git_repo = Repo::from_path(&test_repo.dir)?;
            let (name, commit_hash) = git_repo.get_main_or_master_branch()?;
            assert_eq!(name, "origin/main");
            assert_eq!(commit_hash, oid_to_sha1(&main_origin_oid));
            Ok(())
        }

        mod returns_main {
            use super::*;
            #[test]
            fn when_it_exists() -> Result<()> {
                let test_repo = GitTestRepo::new("main")?;
                let main_oid = test_repo.populate()?;
                let git_repo = Repo::from_path(&test_repo.dir)?;
                let (name, commit_hash) = git_repo.get_main_or_master_branch()?;
                assert_eq!(name, "main");
                assert_eq!(commit_hash, oid_to_sha1(&main_oid));
                Ok(())
            }

            #[test]
            fn when_it_exists_and_other_branch_checkedout() -> Result<()> {
                let test_repo = GitTestRepo::new("main")?;
                let main_oid = test_repo.populate()?;
                test_repo.create_branch("feature")?;
                test_repo.checkout("feature")?;
                std::fs::write(test_repo.dir.join("t3.md"), "some content")?;
                let feature_oid = test_repo.stage_and_commit("add t3.md")?;

                let git_repo = Repo::from_path(&test_repo.dir)?;
                let (name, commit_hash) = git_repo.get_main_or_master_branch()?;
                assert_eq!(name, "main");
                assert_eq!(commit_hash, oid_to_sha1(&main_oid));
                assert_ne!(commit_hash, oid_to_sha1(&feature_oid));
                Ok(())
            }

            #[test]
            fn when_exists_even_if_master_is_checkedout() -> Result<()> {
                let test_repo = GitTestRepo::new("main")?;
                let main_oid = test_repo.populate()?;
                test_repo.create_branch("master")?;
                test_repo.checkout("master")?;
                std::fs::write(test_repo.dir.join("t3.md"), "some content")?;
                let master_oid = test_repo.stage_and_commit("add t3.md")?;

                let git_repo = Repo::from_path(&test_repo.dir)?;
                let (name, commit_hash) = git_repo.get_main_or_master_branch()?;
                assert_eq!(name, "main");
                assert_eq!(commit_hash, oid_to_sha1(&main_oid));
                assert_ne!(commit_hash, oid_to_sha1(&master_oid));
                Ok(())
            }
        }

        #[test]
        fn returns_master_if_exists_and_main_doesnt() -> Result<()> {
            let test_repo = GitTestRepo::new("master")?;
            let master_oid = test_repo.populate()?;
            test_repo.create_branch("feature")?;
            test_repo.checkout("feature")?;
            std::fs::write(test_repo.dir.join("t3.md"), "some content")?;
            let feature_oid = test_repo.stage_and_commit("add t3.md")?;

            let git_repo = Repo::from_path(&test_repo.dir)?;
            let (name, commit_hash) = git_repo.get_main_or_master_branch()?;
            assert_eq!(name, "master");
            assert_eq!(commit_hash, oid_to_sha1(&master_oid));
            assert_ne!(commit_hash, oid_to_sha1(&feature_oid));
            Ok(())
        }
        #[test]
        fn returns_error_if_no_main_or_master() -> Result<()> {
            let test_repo = GitTestRepo::new("feature")?;
            test_repo.populate()?;
            let git_repo = Repo::from_path(&test_repo.dir)?;
            assert!(git_repo.get_main_or_master_branch().is_err());
            Ok(())
        }
    }

    mod get_origin_url {
        use super::*;

        #[test]
        fn returns_origin_url() -> Result<()> {
            let test_repo = GitTestRepo::default();
            test_repo.add_remote("origin", "https://localhost:1000")?;
            let git_repo = Repo::from_path(&test_repo.dir)?;
            assert_eq!(git_repo.get_origin_url()?, "https://localhost:1000");
            Ok(())
        }
    }
    mod get_checked_out_branch_name {
        use super::*;

        #[test]
        fn returns_checked_out_branch_name() -> Result<()> {
            let test_repo = GitTestRepo::default();
            let _ = test_repo.populate()?;
            // create feature branch
            test_repo.create_branch("example-feature")?;
            test_repo.checkout("example-feature")?;

            let git_repo = Repo::from_path(&test_repo.dir)?;

            assert_eq!(
                git_repo.get_checked_out_branch_name()?,
                "example-feature".to_string()
            );
            Ok(())
        }
    }

    mod get_commits_ahead_behind {
        use super::*;
        mod returns_main {
            use super::*;

            #[test]
            fn when_on_same_commit_return_empty() -> Result<()> {
                let test_repo = GitTestRepo::default();
                let oid = test_repo.populate()?;
                // create feature branch
                test_repo.create_branch("feature")?;
                test_repo.checkout("feature")?;

                let git_repo = Repo::from_path(&test_repo.dir)?;

                let (ahead, behind) =
                    git_repo.get_commits_ahead_behind(&oid_to_sha1(&oid), &oid_to_sha1(&oid))?;
                assert_eq!(ahead, vec![]);
                assert_eq!(behind, vec![]);
                Ok(())
            }

            #[test]
            fn when_2_commit_behind() -> Result<()> {
                let test_repo = GitTestRepo::default();
                test_repo.populate()?;
                // create feature branch
                test_repo.create_branch("feature")?;
                let feature_oid = test_repo.checkout("feature")?;
                // checkout main and add 2 commits
                test_repo.checkout("main")?;
                std::fs::write(test_repo.dir.join("t5.md"), "some content")?;
                let behind_1_oid = test_repo.stage_and_commit("add t5.md")?;
                std::fs::write(test_repo.dir.join("t6.md"), "some content")?;
                let behind_2_oid = test_repo.stage_and_commit("add t6.md")?;

                let git_repo = Repo::from_path(&test_repo.dir)?;

                let (ahead, behind) = git_repo.get_commits_ahead_behind(
                    &oid_to_sha1(&behind_2_oid),
                    &oid_to_sha1(&feature_oid),
                )?;
                assert_eq!(ahead, vec![]);
                assert_eq!(
                    behind,
                    vec![oid_to_sha1(&behind_2_oid), oid_to_sha1(&behind_1_oid),],
                );
                Ok(())
            }

            #[test]
            fn when_2_commit_ahead() -> Result<()> {
                let test_repo = GitTestRepo::default();
                let main_oid = test_repo.populate()?;
                // create feature branch and add 2 commits
                test_repo.create_branch("feature")?;
                test_repo.checkout("feature")?;
                std::fs::write(test_repo.dir.join("t3.md"), "some content")?;
                let ahead_1_oid = test_repo.stage_and_commit("add t3.md")?;
                std::fs::write(test_repo.dir.join("t4.md"), "some content")?;
                let ahead_2_oid = test_repo.stage_and_commit("add t4.md")?;

                let git_repo = Repo::from_path(&test_repo.dir)?;

                let (ahead, behind) = git_repo.get_commits_ahead_behind(
                    &oid_to_sha1(&main_oid),
                    &oid_to_sha1(&ahead_2_oid),
                )?;
                assert_eq!(
                    ahead,
                    vec![oid_to_sha1(&ahead_2_oid), oid_to_sha1(&ahead_1_oid),],
                );
                assert_eq!(behind, vec![]);
                Ok(())
            }

            #[test]
            fn when_2_commit_ahead_and_2_commits_behind() -> Result<()> {
                let test_repo = GitTestRepo::default();
                test_repo.populate()?;
                // create feature branch and add 2 commits
                test_repo.create_branch("feature")?;
                test_repo.checkout("feature")?;
                std::fs::write(test_repo.dir.join("t3.md"), "some content")?;
                let ahead_1_oid = test_repo.stage_and_commit("add t3.md")?;
                std::fs::write(test_repo.dir.join("t4.md"), "some content")?;
                let ahead_2_oid = test_repo.stage_and_commit("add t4.md")?;
                // checkout main and add 2 commits
                test_repo.checkout("main")?;
                std::fs::write(test_repo.dir.join("t5.md"), "some content")?;
                let behind_1_oid = test_repo.stage_and_commit("add t5.md")?;
                std::fs::write(test_repo.dir.join("t6.md"), "some content")?;
                let behind_2_oid = test_repo.stage_and_commit("add t6.md")?;

                let git_repo = Repo::from_path(&test_repo.dir)?;

                let (ahead, behind) = git_repo.get_commits_ahead_behind(
                    &oid_to_sha1(&behind_2_oid),
                    &oid_to_sha1(&ahead_2_oid),
                )?;
                assert_eq!(
                    ahead,
                    vec![oid_to_sha1(&ahead_2_oid), oid_to_sha1(&ahead_1_oid)],
                );
                assert_eq!(
                    behind,
                    vec![oid_to_sha1(&behind_2_oid), oid_to_sha1(&behind_1_oid)],
                );
                Ok(())
            }

            #[test]
            fn includes_every_parent_of_multiple_same_timestamp_merges() -> Result<()> {
                let test_repo = GitTestRepo::default();
                let base_oid = test_repo.populate()?;

                test_repo.create_branch("feature-one")?;
                test_repo.checkout("feature-one")?;
                std::fs::write(test_repo.dir.join("one.md"), "one")?;
                let source_one = test_repo.stage_and_commit("source one")?;

                test_repo.checkout("main")?;
                test_repo.create_branch("feature-two")?;
                test_repo.checkout("feature-two")?;
                std::fs::write(test_repo.dir.join("two.md"), "two")?;
                let source_two = test_repo.stage_and_commit("source two")?;

                test_repo.checkout("main")?;
                let signature = joe_signature();
                let base = test_repo.git_repo.find_commit(base_oid)?;
                let source_one_commit = test_repo.git_repo.find_commit(source_one)?;
                let source_one_tree = source_one_commit.tree()?;
                let merge_one = test_repo.git_repo.commit(
                    Some("HEAD"),
                    &signature,
                    &signature,
                    "merge one",
                    &source_one_tree,
                    &[&base, &source_one_commit],
                )?;

                let merge_one_commit = test_repo.git_repo.find_commit(merge_one)?;
                let source_two_commit = test_repo.git_repo.find_commit(source_two)?;
                let merge_one_tree = merge_one_commit.tree()?;
                let merge_two = test_repo.git_repo.commit(
                    Some("HEAD"),
                    &signature,
                    &signature,
                    "merge two",
                    &merge_one_tree,
                    &[&merge_one_commit, &source_two_commit],
                )?;

                let git_repo = Repo::from_path(&test_repo.dir)?;
                let (ahead, behind) = git_repo
                    .get_commits_ahead_behind(&oid_to_sha1(&base_oid), &oid_to_sha1(&merge_two))?;

                assert_eq!(ahead.first(), Some(&oid_to_sha1(&merge_two)));
                assert_eq!(
                    ahead.into_iter().collect::<std::collections::HashSet<_>>(),
                    [merge_two, merge_one, source_one, source_two]
                        .into_iter()
                        .map(|oid| oid_to_sha1(&oid))
                        .collect()
                );
                assert!(behind.is_empty());
                Ok(())
            }
        }
    }

    mod create_branch_at_commit {
        use super::*;
        #[test]
        fn doesnt_error() -> Result<()> {
            let test_repo = GitTestRepo::default();
            test_repo.populate()?;
            // create feature branch and add 2 commits
            test_repo.create_branch("feature")?;
            test_repo.checkout("feature")?;
            std::fs::write(test_repo.dir.join("t3.md"), "some content")?;
            let ahead_1_oid = test_repo.stage_and_commit("add t3.md")?;
            std::fs::write(test_repo.dir.join("t4.md"), "some content")?;
            test_repo.stage_and_commit("add t4.md")?;

            let git_repo = Repo::from_path(&test_repo.dir)?;

            let branch_name = "test-name-1";
            git_repo.create_branch_at_commit(branch_name, &ahead_1_oid.to_string())?;

            Ok(())
        }

        #[test]
        fn branch_gets_created() -> Result<()> {
            let test_repo = GitTestRepo::default();
            test_repo.populate()?;
            // create feature branch and add 2 commits
            test_repo.create_branch("feature")?;
            test_repo.checkout("feature")?;
            std::fs::write(test_repo.dir.join("t3.md"), "some content")?;
            let ahead_1_oid = test_repo.stage_and_commit("add t3.md")?;
            std::fs::write(test_repo.dir.join("t4.md"), "some content")?;
            test_repo.stage_and_commit("add t4.md")?;

            let git_repo = Repo::from_path(&test_repo.dir)?;

            let branch_name = "test-name-1";
            git_repo.create_branch_at_commit(branch_name, &ahead_1_oid.to_string())?;

            assert!(test_repo.checkout(branch_name).is_ok());
            Ok(())
        }

        #[test]
        fn branch_created_with_correct_commit() -> Result<()> {
            let test_repo = GitTestRepo::default();
            test_repo.populate()?;
            // create feature branch and add 2 commits
            test_repo.create_branch("feature")?;
            test_repo.checkout("feature")?;
            std::fs::write(test_repo.dir.join("t3.md"), "some content")?;
            let ahead_1_oid = test_repo.stage_and_commit("add t3.md")?;
            std::fs::write(test_repo.dir.join("t4.md"), "some content")?;
            test_repo.stage_and_commit("add t4.md")?;

            let git_repo = Repo::from_path(&test_repo.dir)?;

            let branch_name = "test-name-1";
            git_repo.create_branch_at_commit(branch_name, &ahead_1_oid.to_string())?;

            assert_eq!(test_repo.checkout(branch_name)?, ahead_1_oid);
            Ok(())
        }

        mod when_branch_already_exists {
            use super::*;

            #[test]
            fn when_new_tip_specified_it_is_updated() -> Result<()> {
                let test_repo = GitTestRepo::default();
                test_repo.populate()?;
                // create feature branch and add 2 commits
                test_repo.create_branch("feature")?;
                test_repo.checkout("feature")?;
                std::fs::write(test_repo.dir.join("t3.md"), "some content")?;
                let ahead_1_oid = test_repo.stage_and_commit("add t3.md")?;
                std::fs::write(test_repo.dir.join("t4.md"), "some content")?;
                let ahead_2_oid = test_repo.stage_and_commit("add t4.md")?;

                let git_repo = Repo::from_path(&test_repo.dir)?;

                let branch_name = "test-name-1";
                git_repo.create_branch_at_commit(branch_name, &ahead_1_oid.to_string())?;

                git_repo.create_branch_at_commit(branch_name, &ahead_2_oid.to_string())?;
                assert_eq!(test_repo.checkout(branch_name)?, ahead_2_oid);
                Ok(())
            }

            #[test]
            fn when_same_tip_is_specified_it_doesnt_error() -> Result<()> {
                let test_repo = GitTestRepo::default();
                test_repo.populate()?;
                // create feature branch and add 2 commits
                test_repo.create_branch("feature")?;
                test_repo.checkout("feature")?;
                std::fs::write(test_repo.dir.join("t3.md"), "some content")?;
                let ahead_1_oid = test_repo.stage_and_commit("add t3.md")?;
                std::fs::write(test_repo.dir.join("t4.md"), "some content")?;
                test_repo.stage_and_commit("add t4.md")?;

                let git_repo = Repo::from_path(&test_repo.dir)?;

                let branch_name = "test-name-1";
                git_repo.create_branch_at_commit(branch_name, &ahead_1_oid.to_string())?;

                git_repo.create_branch_at_commit(branch_name, &ahead_1_oid.to_string())?;
                assert_eq!(test_repo.checkout(branch_name)?, ahead_1_oid);
                Ok(())
            }

            #[test]
            fn when_branch_is_checkedout_new_tip_specified_it_is_updated() -> Result<()> {
                let test_repo = GitTestRepo::default();
                test_repo.populate()?;
                // create feature branch and add 2 commits
                test_repo.create_branch("feature")?;
                test_repo.checkout("feature")?;
                std::fs::write(test_repo.dir.join("t3.md"), "some content")?;
                let ahead_1_oid = test_repo.stage_and_commit("add t3.md")?;
                std::fs::write(test_repo.dir.join("t4.md"), "some content")?;
                let ahead_2_oid = test_repo.stage_and_commit("add t4.md")?;

                let git_repo = Repo::from_path(&test_repo.dir)?;

                let branch_name = "test-name-1";
                git_repo.create_branch_at_commit(branch_name, &ahead_1_oid.to_string())?;
                test_repo.checkout(branch_name)?;
                git_repo.create_branch_at_commit(branch_name, &ahead_2_oid.to_string())?;
                test_repo.checkout("main")?;

                assert_eq!(test_repo.checkout(branch_name)?, ahead_2_oid);
                Ok(())
            }
        }
    }

    mod create_commit_from_patch {

        use super::*;
        use crate::{
            git::test_helpers::TEST_KEY_1_SIGNER, git_events::generate_patch_event,
            repo_ref::RepoRef,
        };

        async fn generate_patch_from_head_commit(
            test_repo: &GitTestRepo,
        ) -> Result<nostr::prelude::Event> {
            let original_oid = test_repo.git_repo.head()?.peel_to_commit()?.id();
            let git_repo = Repo::from_path(&test_repo.dir)?;
            generate_patch_event(
                &git_repo,
                &git_repo.get_root_commit()?,
                &oid_to_sha1(&original_oid),
                Some(nostr::prelude::EventId::from_byte_array([0; 32])),
                &TEST_KEY_1_SIGNER,
                &RepoRef::try_from((generate_repo_ref_event(), None)).unwrap(),
                None,
                None,
                None,
                &None,
                &[],
            )
            .await
        }
        fn test_patch_applies_to_repository(patch_event: nostr::prelude::Event) -> Result<()> {
            let test_repo = GitTestRepo::default();
            test_repo.populate()?;
            let git_repo = Repo::from_path(&test_repo.dir)?;
            println!("{:?}", patch_event);
            git_repo.create_commit_from_patch(&patch_event, None)?;
            let commit_id = tag_value(&patch_event, "commit")?;
            // does commit with id exist?
            assert!(git_repo.does_commit_exist(&commit_id)?);
            Ok(())
        }

        mod patch_created_as_commit_with_matching_id {
            use super::*;
            use crate::git::test_helpers::joe_signature;

            #[tokio::test]
            async fn simple_signature_author_committer_same_as_git_user_0_unixtime_no_pgp_signature()
            -> Result<()> {
                let source_repo = GitTestRepo::default();
                source_repo.populate()?;
                fs::write(source_repo.dir.join("x1.md"), "some content")?;
                source_repo.stage_and_commit("add x1.md")?;

                test_patch_applies_to_repository(
                    generate_patch_from_head_commit(&source_repo).await?,
                )
            }

            #[tokio::test]
            async fn signature_with_specific_author_time() -> Result<()> {
                let source_repo = GitTestRepo::default();
                source_repo.populate()?;
                fs::write(source_repo.dir.join("x1.md"), "some content")?;
                source_repo.stage_and_commit_custom_signature(
                    "add x1.md",
                    Some(&git2::Signature::new(
                        joe_signature().name().unwrap(),
                        joe_signature().email().unwrap(),
                        &git2::Time::new(5000, 0),
                    )?),
                    None,
                )?;

                test_patch_applies_to_repository(
                    generate_patch_from_head_commit(&source_repo).await?,
                )
            }

            #[tokio::test]
            async fn author_name_and_email_not_current_git_user() -> Result<()> {
                let source_repo = GitTestRepo::default();
                source_repo.populate()?;
                fs::write(source_repo.dir.join("x1.md"), "some content")?;
                source_repo.stage_and_commit_custom_signature(
                    "add x1.md",
                    Some(&git2::Signature::new(
                        "carole",
                        "carole@pm.me",
                        &git2::Time::new(0, 0),
                    )?),
                    None,
                )?;

                test_patch_applies_to_repository(
                    generate_patch_from_head_commit(&source_repo).await?,
                )
            }

            #[tokio::test]
            async fn comiiter_name_and_email_not_current_git_user_or_author() -> Result<()> {
                let source_repo = GitTestRepo::default();
                source_repo.populate()?;
                fs::write(source_repo.dir.join("x1.md"), "some content")?;
                source_repo.stage_and_commit_custom_signature(
                    "add x1.md",
                    Some(&git2::Signature::new(
                        "carole",
                        "carole@pm.me",
                        &git2::Time::new(0, 0),
                    )?),
                    Some(&git2::Signature::new(
                        "bob",
                        "bob@pm.me",
                        &git2::Time::new(0, 0),
                    )?),
                )?;

                test_patch_applies_to_repository(
                    generate_patch_from_head_commit(&source_repo).await?,
                )
            }

            // TODO: pgp signature

            #[tokio::test]
            async fn unique_author_and_commiter_details() -> Result<()> {
                let source_repo = GitTestRepo::default();
                source_repo.populate()?;
                fs::write(source_repo.dir.join("x1.md"), "some content")?;
                source_repo.stage_and_commit_custom_signature(
                    "add x1.md",
                    Some(&git2::Signature::new(
                        "carole",
                        "carole@pm.me",
                        &git2::Time::new(5000, 0),
                    )?),
                    Some(&git2::Signature::new(
                        "bob",
                        "bob@pm.me",
                        &git2::Time::new(1000, 0),
                    )?),
                )?;

                test_patch_applies_to_repository(
                    generate_patch_from_head_commit(&source_repo).await?,
                )
            }
        }
    }

    mod apply_patch_chain {
        use super::*;
        use crate::{
            git::test_helpers::TEST_KEY_1_SIGNER,
            git_events::generate_cover_letter_and_patch_events, repo_ref::RepoRef,
        };

        static BRANCH_NAME: &str = "add-example-feature";
        // returns original_repo, cover_letter_event, patch_events
        async fn generate_test_repo_and_events() -> Result<(
            GitTestRepo,
            nostr::prelude::Event,
            Vec<nostr::prelude::Event>,
        )> {
            let original_repo = GitTestRepo::default();
            let oid3 = original_repo.populate_with_test_branch()?;
            let oid2 = original_repo.git_repo.find_commit(oid3)?.parent_id(0)?;
            let oid1 = original_repo.git_repo.find_commit(oid2)?.parent_id(0)?;
            // TODO: generate cover_letter and patch events
            let git_repo = Repo::from_path(&original_repo.dir)?;

            let mut events = generate_cover_letter_and_patch_events(
                Some(("test".to_string(), "test".to_string())),
                &git_repo,
                &[oid_to_sha1(&oid1), oid_to_sha1(&oid2), oid_to_sha1(&oid3)],
                &TEST_KEY_1_SIGNER,
                &RepoRef::try_from((generate_repo_ref_event(), None)).unwrap(),
                &None,
                &[],
                None,
                None,
            )
            .await?;

            events.reverse();

            Ok((original_repo, events.pop().unwrap(), events))
        }

        mod when_branch_and_commits_dont_exist {
            use super::*;

            mod when_branch_root_is_tip_of_main {
                use super::*;

                #[tokio::test]
                async fn branch_gets_created_with_name_specified_in_proposal() -> Result<()> {
                    let (_, _, patch_events) = generate_test_repo_and_events().await?;
                    let test_repo = GitTestRepo::default();
                    test_repo.populate()?;
                    let git_repo = Repo::from_path(&test_repo.dir)?;
                    git_repo.apply_patch_chain(BRANCH_NAME, patch_events)?;
                    assert!(
                        git_repo
                            .get_local_branch_names()?
                            .contains(&BRANCH_NAME.to_string())
                    );
                    Ok(())
                }

                #[tokio::test]
                async fn branch_checked_out() -> Result<()> {
                    let (_, _, patch_events) = generate_test_repo_and_events().await?;
                    let test_repo = GitTestRepo::default();
                    test_repo.populate()?;
                    let git_repo = Repo::from_path(&test_repo.dir)?;
                    git_repo.apply_patch_chain(BRANCH_NAME, patch_events)?;
                    assert_eq!(
                        git_repo.get_checked_out_branch_name()?,
                        BRANCH_NAME.to_string(),
                    );
                    Ok(())
                }

                #[tokio::test]
                async fn patches_get_created_as_commits() -> Result<()> {
                    let (original_repo, _, patch_events) = generate_test_repo_and_events().await?;
                    let test_repo = GitTestRepo::default();
                    test_repo.populate()?;
                    let git_repo = Repo::from_path(&test_repo.dir)?;
                    git_repo.apply_patch_chain(BRANCH_NAME, patch_events)?;
                    assert_eq!(
                        test_repo.git_repo.head()?.peel_to_commit()?.id(),
                        original_repo.git_repo.head()?.peel_to_commit()?.id(),
                    );
                    Ok(())
                }

                #[tokio::test]
                async fn branch_tip_is_most_recent_patch() -> Result<()> {
                    let (original_repo, _, patch_events) = generate_test_repo_and_events().await?;
                    let test_repo = GitTestRepo::default();
                    test_repo.populate()?;
                    let git_repo = Repo::from_path(&test_repo.dir)?;
                    git_repo.apply_patch_chain(BRANCH_NAME, patch_events)?;
                    assert_eq!(
                        git_repo.get_tip_of_branch(BRANCH_NAME)?,
                        oid_to_sha1(&original_repo.git_repo.head()?.peel_to_commit()?.id(),),
                    );
                    Ok(())
                }

                #[tokio::test]
                async fn previously_checked_out_branch_tip_does_not_change() -> Result<()> {
                    let (_, _, patch_events) = generate_test_repo_and_events().await?;
                    let test_repo = GitTestRepo::default();
                    test_repo.populate()?;
                    let existing_branch = test_repo.get_checked_out_branch_name()?;
                    let git_repo = Repo::from_path(&test_repo.dir)?;
                    let previous_tip_of_existing_branch =
                        git_repo.get_tip_of_branch(existing_branch.as_str())?;
                    git_repo.apply_patch_chain(BRANCH_NAME, patch_events)?;
                    assert_eq!(
                        previous_tip_of_existing_branch,
                        git_repo.get_tip_of_branch(existing_branch.as_str())?,
                    );
                    Ok(())
                }

                #[tokio::test]
                async fn returns_all_patches_applied() -> Result<()> {
                    let (_, _, patch_events) = generate_test_repo_and_events().await?;
                    let test_repo = GitTestRepo::default();
                    test_repo.populate()?;
                    let git_repo = Repo::from_path(&test_repo.dir)?;
                    let res = git_repo.apply_patch_chain(BRANCH_NAME, patch_events)?;
                    assert_eq!(res.len(), 3);
                    Ok(())
                }
            }

            mod when_branch_root_is_tip_behind_main {
                use super::*;

                #[tokio::test]
                async fn branch_gets_created_with_name_specified_in_proposal() -> Result<()> {
                    let (_, _, patch_events) = generate_test_repo_and_events().await?;
                    let test_repo = GitTestRepo::default();
                    test_repo.populate()?;
                    std::fs::write(test_repo.dir.join("m3.md"), "some content")?;
                    test_repo.stage_and_commit("add m3.md")?;
                    let git_repo = Repo::from_path(&test_repo.dir)?;
                    git_repo.apply_patch_chain(BRANCH_NAME, patch_events)?;
                    assert!(
                        git_repo
                            .get_local_branch_names()?
                            .contains(&BRANCH_NAME.to_string())
                    );
                    Ok(())
                }

                #[tokio::test]
                async fn branch_checked_out() -> Result<()> {
                    let (_, _, patch_events) = generate_test_repo_and_events().await?;
                    let test_repo = GitTestRepo::default();
                    test_repo.populate()?;
                    std::fs::write(test_repo.dir.join("m3.md"), "some content")?;
                    test_repo.stage_and_commit("add m3.md")?;
                    let git_repo = Repo::from_path(&test_repo.dir)?;
                    git_repo.apply_patch_chain(BRANCH_NAME, patch_events)?;
                    assert_eq!(
                        git_repo.get_checked_out_branch_name()?,
                        BRANCH_NAME.to_string(),
                    );
                    Ok(())
                }

                #[tokio::test]
                async fn branch_tip_is_most_recent_patch() -> Result<()> {
                    let (original_repo, _, patch_events) = generate_test_repo_and_events().await?;
                    let test_repo = GitTestRepo::default();
                    test_repo.populate()?;
                    std::fs::write(test_repo.dir.join("m3.md"), "some content")?;
                    test_repo.stage_and_commit("add m3.md")?;
                    let git_repo = Repo::from_path(&test_repo.dir)?;
                    git_repo.apply_patch_chain(BRANCH_NAME, patch_events)?;
                    assert_eq!(
                        git_repo.get_tip_of_branch(BRANCH_NAME)?,
                        oid_to_sha1(&original_repo.git_repo.head()?.peel_to_commit()?.id(),),
                    );
                    Ok(())
                }

                #[tokio::test]
                async fn previously_checked_out_branch_tip_does_not_change() -> Result<()> {
                    let (_, _, patch_events) = generate_test_repo_and_events().await?;
                    let test_repo = GitTestRepo::default();
                    test_repo.populate()?;
                    std::fs::write(test_repo.dir.join("m3.md"), "some content")?;
                    test_repo.stage_and_commit("add m3.md")?;
                    let existing_branch = test_repo.get_checked_out_branch_name()?;
                    let git_repo = Repo::from_path(&test_repo.dir)?;
                    let previous_tip_of_existing_branch =
                        git_repo.get_tip_of_branch(existing_branch.as_str())?;
                    git_repo.apply_patch_chain(BRANCH_NAME, patch_events)?;
                    assert_eq!(
                        previous_tip_of_existing_branch,
                        git_repo.get_tip_of_branch(existing_branch.as_str())?,
                    );
                    Ok(())
                }

                #[tokio::test]
                async fn returns_all_patches_applied() -> Result<()> {
                    let (_, _, patch_events) = generate_test_repo_and_events().await?;
                    let test_repo = GitTestRepo::default();
                    test_repo.populate()?;
                    let git_repo = Repo::from_path(&test_repo.dir)?;
                    let res = git_repo.apply_patch_chain(BRANCH_NAME, patch_events)?;
                    assert_eq!(res.len(), 3);
                    Ok(())
                }
            }

            // TODO when_proposal_root_is_tip_ahead_of_main_and_doesnt_exist
        }

        mod when_branch_and_first_commits_exists {
            use super::*;

            mod when_branch_already_checked_out {
                use super::*;

                #[tokio::test]
                async fn branch_tip_is_most_recent_patch() -> Result<()> {
                    let (original_repo, _, mut patch_events) =
                        generate_test_repo_and_events().await?;
                    let test_repo = GitTestRepo::default();
                    test_repo.populate()?;
                    let git_repo = Repo::from_path(&test_repo.dir)?;
                    git_repo.apply_patch_chain(BRANCH_NAME, vec![patch_events.pop().unwrap()])?;
                    git_repo.apply_patch_chain(BRANCH_NAME, patch_events)?;

                    assert_eq!(
                        git_repo.get_tip_of_branch(BRANCH_NAME)?,
                        oid_to_sha1(&original_repo.git_repo.head()?.peel_to_commit()?.id(),),
                    );
                    Ok(())
                }

                #[tokio::test]
                async fn returns_all_patches_applied() -> Result<()> {
                    let (_, _, mut patch_events) = generate_test_repo_and_events().await?;
                    let test_repo = GitTestRepo::default();
                    test_repo.populate()?;
                    let git_repo = Repo::from_path(&test_repo.dir)?;
                    git_repo.apply_patch_chain(BRANCH_NAME, vec![patch_events.pop().unwrap()])?;
                    let res = git_repo.apply_patch_chain(BRANCH_NAME, patch_events)?;
                    assert_eq!(res.len(), 2);
                    Ok(())
                }
            }
            mod when_branch_not_checked_out {
                use super::*;

                #[tokio::test]
                async fn branch_tip_is_most_recent_patch() -> Result<()> {
                    let (original_repo, _, mut patch_events) =
                        generate_test_repo_and_events().await?;
                    let test_repo = GitTestRepo::default();
                    test_repo.populate()?;
                    let git_repo = Repo::from_path(&test_repo.dir)?;
                    git_repo.apply_patch_chain(BRANCH_NAME, vec![patch_events.pop().unwrap()])?;
                    git_repo.checkout("main")?;
                    git_repo.apply_patch_chain(BRANCH_NAME, patch_events)?;

                    assert_eq!(
                        git_repo.get_tip_of_branch(BRANCH_NAME)?,
                        oid_to_sha1(&original_repo.git_repo.head()?.peel_to_commit()?.id(),),
                    );
                    Ok(())
                }

                #[tokio::test]
                async fn branch_checked_out() -> Result<()> {
                    let (_, _, mut patch_events) = generate_test_repo_and_events().await?;
                    let test_repo = GitTestRepo::default();
                    test_repo.populate()?;
                    let git_repo = Repo::from_path(&test_repo.dir)?;
                    git_repo.apply_patch_chain(BRANCH_NAME, vec![patch_events.pop().unwrap()])?;
                    git_repo.checkout("main")?;
                    git_repo.apply_patch_chain(BRANCH_NAME, patch_events)?;

                    assert_eq!(
                        git_repo.get_checked_out_branch_name()?,
                        BRANCH_NAME.to_string(),
                    );
                    Ok(())
                }

                #[tokio::test]
                async fn returns_all_patches_applied() -> Result<()> {
                    let (_, _, mut patch_events) = generate_test_repo_and_events().await?;
                    let test_repo = GitTestRepo::default();
                    test_repo.populate()?;
                    let git_repo = Repo::from_path(&test_repo.dir)?;
                    git_repo.apply_patch_chain(BRANCH_NAME, vec![patch_events.pop().unwrap()])?;
                    git_repo.checkout("main")?;
                    let res = git_repo.apply_patch_chain(BRANCH_NAME, patch_events)?;
                    assert_eq!(res.len(), 2);
                    Ok(())
                }
            }
            // TODO when branch ahead (rebased or user commits)
        }
        mod when_branch_exists_and_is_up_to_date {
            use super::*;

            mod when_branch_already_checked_out {
                use super::*;

                #[tokio::test]
                async fn returns_all_patches_applied_0() -> Result<()> {
                    let (_, _, patch_events) = generate_test_repo_and_events().await?;
                    let test_repo = GitTestRepo::default();
                    test_repo.populate()?;
                    let git_repo = Repo::from_path(&test_repo.dir)?;
                    git_repo.apply_patch_chain(BRANCH_NAME, patch_events.clone())?;
                    let res = git_repo.apply_patch_chain(BRANCH_NAME, patch_events)?;
                    assert_eq!(res.len(), 0);
                    Ok(())
                }
            }
            mod when_branch_not_checked_out {
                use super::*;

                #[tokio::test]
                async fn branch_checked_out() -> Result<()> {
                    let (_, _, patch_events) = generate_test_repo_and_events().await?;
                    let test_repo = GitTestRepo::default();
                    test_repo.populate()?;
                    let git_repo = Repo::from_path(&test_repo.dir)?;
                    git_repo.apply_patch_chain(BRANCH_NAME, patch_events.clone())?;
                    git_repo.checkout("main")?;
                    git_repo.apply_patch_chain(BRANCH_NAME, patch_events)?;

                    assert_eq!(
                        git_repo.get_checked_out_branch_name()?,
                        BRANCH_NAME.to_string(),
                    );
                    Ok(())
                }

                #[tokio::test]
                async fn returns_all_patches_applied_0() -> Result<()> {
                    let (_, _, patch_events) = generate_test_repo_and_events().await?;
                    let test_repo = GitTestRepo::default();
                    test_repo.populate()?;
                    let git_repo = Repo::from_path(&test_repo.dir)?;
                    git_repo.apply_patch_chain(BRANCH_NAME, patch_events.clone())?;
                    git_repo.checkout("main")?;
                    let res = git_repo.apply_patch_chain(BRANCH_NAME, patch_events)?;
                    assert_eq!(res.len(), 0);
                    Ok(())
                }
            }
        }
    }
    mod parse_starting_commits {
        use super::*;

        mod head_1_returns_latest_commit {
            use super::*;

            #[test]
            fn when_on_main_and_other_commits_are_more_recent_on_feature_branch() -> Result<()> {
                let test_repo = GitTestRepo::default();
                let git_repo = Repo::from_path(&test_repo.dir)?;
                test_repo.populate_with_test_branch()?;
                test_repo.checkout("main")?;

                assert_eq!(
                    git_repo.parse_starting_commits("HEAD~1")?,
                    vec![str_to_sha1("431b84edc0d2fa118d63faa3c2db9c73d630a5ae")?],
                );
                Ok(())
            }

            #[test]
            fn when_checked_out_branch_ahead_of_main() -> Result<()> {
                let test_repo = GitTestRepo::default();
                let git_repo = Repo::from_path(&test_repo.dir)?;
                test_repo.populate_with_test_branch()?;

                assert_eq!(
                    git_repo.parse_starting_commits("HEAD~1")?,
                    vec![str_to_sha1("82ff2bcc9aa94d1bd8faee723d4c8cc190d6061c")?],
                );
                Ok(())
            }
        }
        mod head_2_returns_latest_2_commits_youngest_first {
            use super::*;

            #[test]
            fn when_on_main_and_other_commits_are_more_recent_on_feature_branch() -> Result<()> {
                let test_repo = GitTestRepo::default();
                let git_repo = Repo::from_path(&test_repo.dir)?;
                test_repo.populate_with_test_branch()?;
                test_repo.checkout("main")?;

                assert_eq!(
                    git_repo.parse_starting_commits("HEAD~2")?,
                    vec![
                        str_to_sha1("431b84edc0d2fa118d63faa3c2db9c73d630a5ae")?,
                        str_to_sha1("af474d8d271490e5c635aad337abdc050034b16a")?,
                    ],
                );
                Ok(())
            }
        }
        mod head_3_returns_latest_3_commits_youngest_first {
            use super::*;

            #[test]
            fn when_checked_out_branch_ahead_of_main() -> Result<()> {
                let test_repo = GitTestRepo::default();
                let git_repo = Repo::from_path(&test_repo.dir)?;
                test_repo.populate_with_test_branch()?;

                assert_eq!(
                    git_repo.parse_starting_commits("HEAD~3")?,
                    vec![
                        str_to_sha1("82ff2bcc9aa94d1bd8faee723d4c8cc190d6061c")?,
                        str_to_sha1("a23e6b05aaeb7d1471b4a838b51f337d5644eeb0")?,
                        str_to_sha1("7ab82116068982671a8111f27dc10599172334b2")?,
                    ],
                );
                Ok(())
            }
        }
        mod range_of_3_commits_not_in_branch_history_returns_3_commits_youngest_first {
            use super::*;

            #[test]
            fn when_checked_out_branch_ahead_of_main() -> Result<()> {
                let test_repo = GitTestRepo::default();
                let git_repo = Repo::from_path(&test_repo.dir)?;
                test_repo.populate_with_test_branch()?;
                test_repo.checkout("main")?;

                assert_eq!(
                    git_repo.parse_starting_commits("af474d8..a23e6b0")?,
                    vec![
                        str_to_sha1("a23e6b05aaeb7d1471b4a838b51f337d5644eeb0")?,
                        str_to_sha1("7ab82116068982671a8111f27dc10599172334b2")?,
                        str_to_sha1("431b84edc0d2fa118d63faa3c2db9c73d630a5ae")?,
                    ],
                );
                Ok(())
            }
        }
    }
    mod ancestor_of {
        use super::*;

        #[test]
        fn deep_ancestor_returns_true() -> Result<()> {
            let test_repo = GitTestRepo::default();
            let from_main_in_feature_history = test_repo.populate()?;

            // create feature branch and add 2 commits
            test_repo.create_branch("feature")?;

            test_repo.checkout("feature")?;
            std::fs::write(test_repo.dir.join("t3.md"), "some content")?;
            test_repo.stage_and_commit("add t3.md")?;
            std::fs::write(test_repo.dir.join("t4.md"), "some content")?;
            let ahead_2_oid = test_repo.stage_and_commit("add t4.md")?;

            let git_repo = Repo::from_path(&test_repo.dir)?;

            assert!(git_repo.ancestor_of(
                &oid_to_sha1(&ahead_2_oid),
                &oid_to_sha1(&from_main_in_feature_history)
            )?);
            Ok(())
        }

        #[test]
        fn commit_parent_returns_true() -> Result<()> {
            let test_repo = GitTestRepo::default();
            test_repo.populate()?;

            // create feature branch and add 2 commits
            test_repo.create_branch("feature")?;

            test_repo.checkout("feature")?;
            std::fs::write(test_repo.dir.join("t3.md"), "some content")?;
            let ahead_1_oid = test_repo.stage_and_commit("add t3.md")?;
            std::fs::write(test_repo.dir.join("t4.md"), "some content")?;
            let ahead_2_oid = test_repo.stage_and_commit("add t4.md")?;

            let git_repo = Repo::from_path(&test_repo.dir)?;

            assert!(git_repo.ancestor_of(&oid_to_sha1(&ahead_2_oid), &oid_to_sha1(&ahead_1_oid))?);
            Ok(())
        }

        #[test]
        fn same_commit_returns_false() -> Result<()> {
            let test_repo = GitTestRepo::default();
            test_repo.populate()?;

            // create feature branch and add 2 commits
            test_repo.create_branch("feature")?;

            test_repo.checkout("feature")?;
            std::fs::write(test_repo.dir.join("t3.md"), "some content")?;
            test_repo.stage_and_commit("add t3.md")?;
            std::fs::write(test_repo.dir.join("t4.md"), "some content")?;
            let ahead_2_oid = test_repo.stage_and_commit("add t4.md")?;

            let git_repo = Repo::from_path(&test_repo.dir)?;

            assert!(!git_repo.ancestor_of(&oid_to_sha1(&ahead_2_oid), &oid_to_sha1(&ahead_2_oid))?);
            Ok(())
        }

        #[test]
        fn commit_not_in_history_returns_false() -> Result<()> {
            let test_repo = GitTestRepo::default();
            test_repo.populate()?;

            // create feature branch and add 2 commits
            test_repo.create_branch("feature")?;

            // create commit not in feature history
            std::fs::write(test_repo.dir.join("notfeature.md"), "some content")?;
            let on_main_after_feature = test_repo.stage_and_commit("add notfeature.md")?;

            test_repo.checkout("feature")?;
            std::fs::write(test_repo.dir.join("t3.md"), "some content")?;
            test_repo.stage_and_commit("add t3.md")?;
            std::fs::write(test_repo.dir.join("t4.md"), "some content")?;
            let ahead_2_oid = test_repo.stage_and_commit("add t4.md")?;

            let git_repo = Repo::from_path(&test_repo.dir)?;

            assert!(!git_repo.ancestor_of(
                &oid_to_sha1(&ahead_2_oid),
                &oid_to_sha1(&on_main_after_feature)
            )?);
            Ok(())
        }
    }

    mod worktree {
        use super::*;

        #[test]
        fn get_path_returns_worktree_working_dir() -> Result<()> {
            let test_repo = GitTestRepo::default();
            test_repo.populate()?;

            let worktree_repo = test_repo.create_worktree("wt-branch")?;
            let git_repo = Repo::from_path(&worktree_repo.dir)?;

            let path = git_repo.get_path()?;
            // get_path() should return the worktree's working directory, not
            // somewhere inside the main repo's .git/worktrees/
            assert_eq!(path.canonicalize()?, worktree_repo.dir.canonicalize()?,);
            Ok(())
        }

        #[test]
        fn get_path_returns_normal_repo_working_dir() -> Result<()> {
            let test_repo = GitTestRepo::default();
            test_repo.populate()?;

            let git_repo = Repo::from_path(&test_repo.dir)?;
            let path = git_repo.get_path()?;
            assert_eq!(path.canonicalize()?, test_repo.dir.canonicalize()?,);
            Ok(())
        }

        #[test]
        fn from_path_works_with_worktree_dir() -> Result<()> {
            let test_repo = GitTestRepo::default();
            test_repo.populate()?;

            let worktree_repo = test_repo.create_worktree("wt-open")?;
            // Opening from the worktree's working directory should succeed
            let git_repo = Repo::from_path(&worktree_repo.dir)?;
            // And get_path() should return the worktree dir
            assert_eq!(
                git_repo.get_path()?.canonicalize()?,
                worktree_repo.dir.canonicalize()?,
            );
            Ok(())
        }

        #[test]
        fn worktree_can_read_branches() -> Result<()> {
            let test_repo = GitTestRepo::default();
            test_repo.populate()?;

            let worktree_repo = test_repo.create_worktree("wt-branches")?;
            let git_repo = Repo::from_path(&worktree_repo.dir)?;

            let branches = git_repo.get_local_branch_names()?;
            assert!(branches.contains(&"main".to_string()));
            assert!(branches.contains(&"wt-branches".to_string()));
            Ok(())
        }

        #[test]
        fn worktree_can_read_git_config() -> Result<()> {
            let test_repo = GitTestRepo::default();
            test_repo.populate()?;

            let worktree_repo = test_repo.create_worktree("wt-config")?;
            let git_repo = Repo::from_path(&worktree_repo.dir)?;

            // nostr.repo is set by GitTestRepo::default() on the main repo
            // and should be readable from the worktree since config is shared
            let nostr_repo = git_repo.get_git_config_item("nostr.repo", None)?;
            assert!(nostr_repo.is_some());
            Ok(())
        }

        #[test]
        fn worktree_get_head_commit_works() -> Result<()> {
            let test_repo = GitTestRepo::default();
            test_repo.populate()?;

            let worktree_repo = test_repo.create_worktree("wt-head")?;
            let git_repo = Repo::from_path(&worktree_repo.dir)?;

            // Should not error - worktree has its own HEAD
            let _head = git_repo.get_head_commit()?;
            Ok(())
        }

        #[test]
        fn worktree_files_accessible_from_get_path() -> Result<()> {
            let test_repo = GitTestRepo::default();
            test_repo.populate()?;

            let worktree_repo = test_repo.create_worktree("wt-files")?;
            let git_repo = Repo::from_path(&worktree_repo.dir)?;

            // Create a file in the worktree
            let test_file = worktree_repo.dir.join("worktree-test.txt");
            fs::write(&test_file, "hello from worktree")?;

            // get_path() should point to the worktree dir where the file lives
            let path = git_repo.get_path()?;
            assert!(path.join("worktree-test.txt").exists());
            Ok(())
        }

        #[test]
        fn worktree_opened_via_git_dir_env_works() -> Result<()> {
            let test_repo = GitTestRepo::default();
            test_repo.populate()?;

            let worktree_repo = test_repo.create_worktree("wt-gitdir")?;

            // In a worktree, GIT_DIR points to the worktree-specific git dir
            // (e.g., .git/worktrees/<name>). Simulate what git does when
            // calling a remote helper.
            let git_dir = worktree_repo.git_repo.path().to_path_buf();
            let git_repo = Repo::from_path(&git_dir)?;

            // get_path() should still return the worktree working directory
            assert_eq!(
                git_repo.get_path()?.canonicalize()?,
                worktree_repo.dir.canonicalize()?,
            );
            Ok(())
        }
    }

    mod most_advanced_merge_base_with_default {
        use super::*;

        /// When the local default branch has advanced past the stale
        /// `origin/main` remote-tracking ref, the merge-base of a feature
        /// branch forked off the advanced local main must equal the advanced
        /// main tip, not the stale origin tip. This is the unit-level guard for
        /// the multi-remote stale-origin bug.
        #[test]
        fn prefers_advanced_local_main_over_stale_origin() -> Result<()> {
            let test_repo = GitTestRepo::default();
            // initial commit on main = the stale baseline.
            let stale = test_repo.populate()?;

            // Fabricate a stale `origin/main` remote-tracking ref at the
            // baseline commit.
            test_repo.git_repo.reference(
                "refs/remotes/origin/main",
                stale,
                true,
                "stale origin/main",
            )?;

            // Advance local main one commit (simulating a pull from another
            // remote). origin/main stays at `stale`.
            fs::write(test_repo.dir.join("main-advance.md"), "content")?;
            let advanced = test_repo.stage_and_commit("advance main")?;

            // Feature branch one commit off the advanced main tip.
            test_repo.create_branch("feature")?;
            test_repo.checkout("feature")?;
            fs::write(test_repo.dir.join("feature.md"), "content")?;
            let tip = test_repo.stage_and_commit("feature commit")?;

            let git_repo = Repo::from_path(&test_repo.dir)?;

            let base = git_repo
                .get_most_advanced_merge_base_with_default(&oid_to_sha1(&tip), None)?
                .expect("a default branch is visible");

            assert_eq!(
                base,
                oid_to_sha1(&advanced),
                "merge-base should be the advanced local main, not the stale origin/main",
            );
            assert_ne!(
                base,
                oid_to_sha1(&stale),
                "merge-base must not be the stale origin/main baseline",
            );
            Ok(())
        }

        #[test]
        fn named_target_branch_controls_merge_base_and_ahead_commits() -> Result<()> {
            let test_repo = GitTestRepo::default();
            test_repo.populate()?;
            test_repo.create_branch("release/2.x")?;
            test_repo.checkout("release/2.x")?;
            fs::write(test_repo.dir.join("release.md"), "release")?;
            let release_tip = test_repo.stage_and_commit("advance release")?;

            test_repo.create_branch("pr/fix")?;
            test_repo.checkout("pr/fix")?;
            fs::write(test_repo.dir.join("fix.md"), "fix")?;
            let proposal_tip = test_repo.stage_and_commit("fix release")?;
            let git_repo = Repo::from_path(&test_repo.dir)?;

            assert_eq!(
                git_repo.get_most_advanced_merge_base_with_branch(
                    &oid_to_sha1(&proposal_tip),
                    "release/2.x",
                )?,
                Some(oid_to_sha1(&release_tip)),
            );
            assert_eq!(
                git_repo.get_commits_ahead_of_branch(&oid_to_sha1(&proposal_tip), "release/2.x",)?,
                vec![oid_to_sha1(&proposal_tip)],
            );
            Ok(())
        }

        /// `get_default_branch_tips` collects both the local default branch and
        /// every remote default branch, deduplicating identical tips.
        #[test]
        fn default_branch_tips_include_local_and_remotes() -> Result<()> {
            let test_repo = GitTestRepo::default();
            let baseline = test_repo.populate()?;

            // A remote-tracking ref at the baseline (same tip as local main).
            test_repo.git_repo.reference(
                "refs/remotes/gitlab/main",
                baseline,
                true,
                "gitlab/main",
            )?;

            let git_repo = Repo::from_path(&test_repo.dir)?;
            let tips = git_repo.get_default_branch_tips(None)?;

            // local main and gitlab/main share the baseline tip; dedup → 1.
            assert_eq!(
                tips,
                vec![oid_to_sha1(&baseline)],
                "identical default-branch tips should be deduplicated",
            );
            Ok(())
        }

        /// A repository whose default branch is neither `main` nor `master`
        /// (e.g. `develop`) is resolved via the nostr-declared name, and its
        /// tip is collected — the name guess alone would miss it entirely.
        #[test]
        fn declared_non_main_default_branch_is_resolved() -> Result<()> {
            let test_repo = GitTestRepo::new("develop")?;
            let baseline = test_repo.populate()?;

            let git_repo = Repo::from_path(&test_repo.dir)?;

            assert_eq!(
                git_repo.get_default_branch_name(Some("develop"))?,
                Some("develop".to_string()),
                "declared `develop` should resolve when the branch exists",
            );
            assert_eq!(
                git_repo.get_default_branch_tips(Some("develop"))?,
                vec![oid_to_sha1(&baseline)],
                "the declared default branch tip should be collected",
            );
            // without the declaration the name guess finds neither main nor
            // master, so nothing resolves.
            assert_eq!(
                git_repo.get_default_branch_name(None)?,
                None,
                "name guess should not invent a default branch",
            );
            Ok(())
        }

        /// A declared name that does not exist anywhere is ignored and
        /// resolution falls through to the remote HEAD symref.
        #[test]
        fn remote_head_symref_resolves_default_branch() -> Result<()> {
            let test_repo = GitTestRepo::new("develop")?;
            let develop_tip = test_repo.populate()?;

            // a configured remote named origin so it is enumerated by
            // git_repo.remotes(), plus a remote copy of develop and a HEAD
            // symref pointing at it.
            test_repo
                .git_repo
                .remote("origin", "https://example.com/repo.git")?;
            test_repo.git_repo.reference(
                "refs/remotes/origin/develop",
                develop_tip,
                true,
                "origin/develop",
            )?;
            test_repo.git_repo.reference_symbolic(
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/develop",
                true,
                "origin/HEAD",
            )?;

            let git_repo = Repo::from_path(&test_repo.dir)?;

            // declared name doesn't exist → fall through to remote HEAD.
            assert_eq!(
                git_repo.get_default_branch_name(Some("nonexistent"))?,
                Some("develop".to_string()),
                "should fall through to the remote HEAD symref",
            );
            assert_eq!(
                git_repo.get_remote_head_branch_name("origin")?,
                Some("develop".to_string()),
            );
            Ok(())
        }
    }
}
