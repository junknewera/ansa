//! Materialize live working files in a worktree with a private object store.
//! Snapshot commits are local evidence and have no upstream ancestry.
use crate::{
    auth::Cancel,
    process::git::{self, GitOutput},
};
use ansa_linux::{fs as local_fs, journal::ReadIdentity, local};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{self, BufRead, ErrorKind, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt, symlink},
    },
    path::{Component, Path, PathBuf},
    time::Duration,
};

type Result<T> = std::result::Result<T, &'static str>;
const GIT_OUTPUT: usize = 2 * 1024 * 1024;
const GIT_TIMEOUT: Duration = Duration::from_secs(10);

pub struct Worktree {
    path: PathBuf,
    baseline: String,
    source_head: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotBinding {
    baseline: String,
    source_head: String,
    workspace_device: u64,
    workspace_inode: u64,
    checkout_device: u64,
    checkout_inode: u64,
}

pub struct Frozen {
    commit: String,
    diff: String,
    paths: Vec<String>,
}

impl Frozen {
    pub fn commit(&self) -> &str {
        &self.commit
    }

    pub fn diff(&self) -> &str {
        &self.diff
    }
    pub(crate) fn paths(&self) -> &[String] {
        &self.paths
    }
}

struct InputFile {
    relative: String,
    identity: Option<ReadIdentity>,
    executable: bool,
    link: Option<PathBuf>,
}

impl Worktree {
    pub(crate) fn repository_root(cwd: &Path, stop: &Cancel) -> Result<PathBuf> {
        Ok(PathBuf::from(line(command(
            cwd,
            &["rev-parse", "--show-toplevel"],
            None,
            stop,
        )?)?))
    }

    pub(crate) fn common_directory(cwd: &Path, stop: &Cancel) -> Result<PathBuf> {
        Ok(PathBuf::from(line(command(
            cwd,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            None,
            stop,
        )?)?))
    }

    /// The storage directory belongs to this run and lives outside the source
    /// tree. A caller approves the plan before invoking this operation.
    pub fn capture(
        cwd: &Path,
        storage: &Path,
        excluded: &[PathBuf],
        stop: &Cancel,
    ) -> Result<Self> {
        let root = Self::repository_root(cwd, stop)?;
        let parent = local_fs::private_directory(storage).map_err(|_| "worktree_storage")?;
        let root_dir = local_fs::open_nofollow(&root, local::read_flags())
            .map_err(|_| "worktree_repository")?;
        if !root_dir
            .metadata()
            .map_err(|_| "worktree_repository")?
            .is_dir()
            || storage.starts_with(&root)
        {
            return Err("worktree_storage");
        }
        let head = object_id(command(
            &root,
            &["rev-parse", "--verify", "HEAD^{commit}"],
            None,
            stop,
        )?)?;
        let excluded = excluded
            .iter()
            .map(|path| local_fs::weakly_canonical(path).map_err(|_| "worktree_excluded_path"))
            .collect::<Result<Vec<_>>>()?;
        let inputs = file_names(&root, &excluded, stop)?;
        let path = storage.join("checkout");
        local_fs::create_private_leaf(&path).map_err(|_| "worktree_checkout_exists")?;
        let captured = (|| {
            let format = if head.len() == 64 {
                "--object-format=sha256"
            } else {
                "--object-format=sha1"
            };
            command(
                &path,
                &["init", "--quiet", "--template=", format],
                None,
                stop,
            )?;
            Self::materialize(&root, &path, &parent, &head, inputs, &excluded, stop)
        })();
        match captured {
            Ok(baseline) => {
                let checkout =
                    local_fs::private_directory(&path).map_err(|_| "worktree_storage")?;
                let workspace = root_dir.metadata().map_err(|_| "worktree_repository")?;
                let checkout = checkout.metadata().map_err(|_| "worktree_storage")?;
                let binding = SnapshotBinding {
                    baseline: baseline.clone(),
                    source_head: head.clone(),
                    workspace_device: workspace.dev(),
                    workspace_inode: workspace.ino(),
                    checkout_device: checkout.dev(),
                    checkout_inode: checkout.ino(),
                };
                local::publish_recovered(
                    &parent,
                    "snapshot.json",
                    &serde_json::to_vec(&binding).map_err(|_| "worktree_storage")?,
                )
                .map_err(|_| "worktree_storage")?;
                Ok(Self {
                    path,
                    baseline,
                    source_head: head,
                })
            }
            Err(error) => {
                // This checkout was newly reserved and never exposed to an
                // agent. Keep the failure visible if Git cannot clean it up.
                fs::remove_dir_all(&path).map_err(|_| "worktree_cleanup_unknown")?;
                Err(error)
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn reopen(root: &Path, storage: &Path, stop: &Cancel) -> Result<Self> {
        let directory = local_fs::private_directory(storage).map_err(|_| "worktree_storage")?;
        let bytes = local::read(&directory, "snapshot.json", 2048)
            .map_err(|_| "worktree_storage")?
            .ok_or("worktree_snapshot_missing")?;
        let snapshot: SnapshotBinding =
            serde_json::from_slice(&bytes).map_err(|_| "worktree_storage")?;
        let workspace = local_fs::open_nofollow(root, local::read_flags())
            .and_then(|file| file.metadata())
            .map_err(|_| "worktree_repository")?;
        let path = storage.join("checkout");
        let checkout = local_fs::private_directory(&path)
            .and_then(|file| file.metadata())
            .map_err(|_| "worktree_storage")?;
        if (workspace.dev(), workspace.ino())
            != (snapshot.workspace_device, snapshot.workspace_inode)
            || (checkout.dev(), checkout.ino())
                != (snapshot.checkout_device, snapshot.checkout_inode)
            || !valid_object(&snapshot.baseline)
            || !valid_object(&snapshot.source_head)
            || object_id(command(&path, &["rev-parse", "HEAD"], None, stop)?)? != snapshot.baseline
        {
            return Err("worktree_snapshot_identity");
        }
        Ok(Self {
            path,
            baseline: snapshot.baseline,
            source_head: snapshot.source_head,
        })
    }

    pub fn baseline(&self) -> &str {
        &self.baseline
    }

    pub fn source_head(&self) -> &str {
        &self.source_head
    }

    pub fn freeze(&self, scope: &[String], stop: &Cancel) -> Result<Frozen> {
        let names = file_names(&self.path, &[], stop)?;
        let mut files = Vec::with_capacity(names.len());
        for relative in &names {
            stop.check()?;
            files.push(inspect_input(&self.path, relative)?.0);
        }
        let tree = write_snapshot_tree(&self.path, &files, stop)?;
        check_inputs(&self.path, &files, stop)?;
        if file_names(&self.path, &[], stop)? != names {
            return Err("worktree_source_changed");
        }
        let (diff, paths) = self.checked_diff(&tree, scope, stop)?;
        let commit = object_id(command(
            &self.path,
            &[
                "-c",
                "user.name=ansa",
                "-c",
                "user.email=ansa@localhost",
                "-c",
                "commit.gpgsign=false",
                "commit-tree",
                &tree,
                "-p",
                &self.baseline,
                "-m",
                "Orchestration candidate",
            ],
            None,
            stop,
        )?)?;
        Ok(Frozen {
            commit,
            diff,
            paths,
        })
    }

    pub(crate) fn candidate(&self, number: u8, scope: &[String], stop: &Cancel) -> Result<Frozen> {
        let storage = self.path.parent().ok_or("worktree_storage")?;
        let directory = local_fs::private_directory(storage).map_err(|_| "worktree_storage")?;
        let name = format!("candidate-{number}");
        if let Some(bytes) = local::read(&directory, &name, 128).map_err(|_| "worktree_storage")? {
            let commit = String::from_utf8(bytes).map_err(|_| "worktree_candidate_identity")?;
            if !valid_object(&commit) {
                return Err("worktree_candidate_identity");
            }
            self.check_candidate_parent(&commit, stop)?;
            let (diff, paths) = self.checked_diff(&commit, scope, stop)?;
            return Ok(Frozen {
                commit,
                diff,
                paths,
            });
        }
        let frozen = self.freeze(scope, stop)?;
        local::publish_recovered(&directory, &name, frozen.commit.as_bytes())
            .map_err(|_| "worktree_storage")?;
        Ok(frozen)
    }

    fn checked_diff(
        &self,
        target: &str,
        scope: &[String],
        stop: &Cancel,
    ) -> Result<(String, Vec<String>)> {
        let changed = command(
            &self.path,
            &[
                "diff",
                "--no-renames",
                "--name-only",
                "-z",
                &self.baseline,
                target,
                "--",
            ],
            None,
            stop,
        )?;
        let changed = changed.strip_suffix(&[0]).ok_or("worktree_no_changes")?;
        let mut paths = Vec::new();
        for path in changed.split(|byte| *byte == 0) {
            let path = std::str::from_utf8(path).map_err(|_| "worktree_path_encoding")?;
            if !scope
                .iter()
                .any(|allowed| Path::new(path).starts_with(allowed))
            {
                return Err("worktree_change_outside_approval");
            }
            paths.push(path.to_owned());
        }
        let diff = command(
            &self.path,
            &[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                &self.baseline,
                target,
                "--",
            ],
            None,
            stop,
        )?;
        Ok((
            String::from_utf8(diff).map_err(|_| "worktree_diff_encoding")?,
            paths,
        ))
    }

    /// A candidate with whitespace errors remains inspectable and repairable.
    /// Only Git's whitespace status is a finding; a broken invocation is an error.
    pub(crate) fn whitespace_finding(
        &self,
        frozen: &Frozen,
        stop: &Cancel,
    ) -> Result<Option<String>> {
        let (text, status) = git::stream(
            &self.path,
            &[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--check",
                &self.baseline,
                frozen.commit(),
                "--",
            ],
            None,
            GIT_TIMEOUT,
            stop,
            |out| {
                let mut excerpt = Vec::new();
                // Match the existing command-check output budget.
                out.take(8192)
                    .read_to_end(&mut excerpt)
                    .map_err(|_| "candidate_diff_check")?;
                io::copy(out, &mut io::sink()).map_err(|_| "candidate_diff_check")?;
                Ok(String::from_utf8_lossy(&excerpt).into_owned())
            },
        )?;
        match status.code() {
            Some(0) => Ok(None),
            Some(2) => Ok(Some(format!("git diff --check: {text}"))),
            _ => Err("candidate_diff_check"),
        }
    }

    fn check_candidate_parent(&self, commit: &str, stop: &Cancel) -> Result<()> {
        let parent = object_id(command(
            &self.path,
            &["rev-parse", &format!("{commit}^")],
            None,
            stop,
        )?)?;
        if parent != self.baseline {
            return Err("worktree_candidate_identity");
        }
        Ok(())
    }

    pub(crate) fn inspect_candidate(
        &self,
        commit: &str,
        scope: &[String],
        stop: &Cancel,
    ) -> Result<Frozen> {
        if !valid_object(commit) {
            return Err("worktree_candidate_identity");
        }
        self.check_candidate_parent(commit, stop)?;
        let (diff, paths) = self.checked_diff(commit, scope, stop)?;
        Ok(Frozen {
            commit: commit.into(),
            diff,
            paths,
        })
    }

    /// Apply only the reviewed delta against the snapshot of the user's files.
    /// The Git index and refs of the destination are outside this operation.
    pub(crate) fn apply_candidate(
        &self,
        root: &Path,
        frozen: &Frozen,
        stop: &Cancel,
        dispatch: Option<impl FnOnce(&[u8]) -> Result<()>>,
    ) -> Result<()> {
        let storage = self.path.parent().ok_or("worktree_storage")?;
        let directory = local_fs::private_directory(storage).map_err(|_| "worktree_storage")?;
        let commit = frozen.commit.as_bytes();
        let read = |name| local::read(&directory, name, 128).map_err(|_| "candidate_apply_storage");
        if let Some(done) = read("applied-candidate")? {
            return if done == commit {
                Ok(())
            } else {
                Err("candidate_apply_identity")
            };
        }
        let pending = read("apply-intent")?;
        if pending.as_deref().is_some_and(|id| id != commit) {
            return Err("candidate_apply_identity");
        }
        let states = || -> Result<(bool, bool)> {
            let mut before = true;
            let mut after = true;
            for path in &frozen.paths {
                stop.check()?;
                let original = self.tree_entry(&self.baseline, path, stop)?;
                let expected = self.tree_entry(&frozen.commit, path, stop)?;
                let actual = self.workspace_entry(root, path, stop)?;
                before &= actual == original;
                after &= actual == expected;
            }
            Ok((before, after))
        };
        let (before, after) = states()?;
        if !before && !after {
            return Err(if pending.is_some() {
                "candidate_apply_effect_unknown"
            } else {
                "candidate_apply_conflict"
            });
        }
        if before && !after {
            let dispatch = dispatch.ok_or("candidate_apply_failed")?;
            let patch = command(
                &self.path,
                &[
                    "diff",
                    "--binary",
                    "--full-index",
                    "--no-renames",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--src-prefix=a/",
                    "--dst-prefix=b/",
                    &self.baseline,
                    &frozen.commit,
                    "--",
                ],
                None,
                stop,
            )?;
            input_command(&patch, |input| {
                command(
                    root,
                    &["apply", "--no-index", "--check", "--whitespace=nowarn", "-"],
                    Some(input),
                    stop,
                )
            })
            .map_err(|_| "candidate_apply_conflict")?;
            if !states()?.0 {
                return Err("candidate_apply_conflict");
            }
            local::publish_recovered(&directory, "apply-intent", commit)
                .map_err(|_| "candidate_apply_storage")?;
            let result = dispatch(&patch);
            if result == Err("candidate_apply_effect_unknown") {
                return result;
            }
            let (still_before, now_after) =
                states().map_err(|_| "candidate_apply_effect_unknown")?;
            if !now_after {
                return if still_before && result.is_err() {
                    Err("candidate_apply_failed")
                } else {
                    Err("candidate_apply_effect_unknown")
                };
            }
        }
        for path in &frozen.paths {
            let (entry, file) = inspect_input(root, path)?;
            if let Some(file) = file {
                file.sync_all()
                    .map_err(|_| "candidate_apply_effect_unknown")?;
            }
            for parent in root.join(entry.relative).ancestors().skip(1) {
                if !parent.starts_with(root) {
                    break;
                }
                match local_fs::open_nofollow(parent, local::read_flags()) {
                    Ok(dir) => dir
                        .sync_all()
                        .map_err(|_| "candidate_apply_effect_unknown")?,
                    Err(error) if error.kind() == ErrorKind::NotFound => (),
                    Err(_) => return Err("candidate_apply_effect_unknown"),
                }
            }
        }
        local::publish_recovered(&directory, "applied-candidate", commit)
            .map_err(|_| "candidate_apply_effect_unknown")
    }

    fn tree_entry(&self, commit: &str, path: &str, stop: &Cancel) -> Result<Option<String>> {
        let pathspec = format!(":(literal){path}");
        let bytes = command(
            &self.path,
            &["ls-tree", "-z", commit, "--", &pathspec],
            None,
            stop,
        )?;
        if bytes.is_empty() {
            return Ok(None);
        }
        let record = bytes.strip_suffix(&[0]).ok_or("candidate_apply_identity")?;
        let tab = record
            .iter()
            .position(|&byte| byte == b'\t')
            .ok_or("candidate_apply_identity")?;
        let (entry, name) = record.split_at(tab);
        if &name[1..] != path.as_bytes() {
            return Err("candidate_apply_identity");
        }
        let entry = std::str::from_utf8(entry).map_err(|_| "candidate_apply_identity")?;
        let (mode, rest) = entry.split_once(' ').ok_or("candidate_apply_identity")?;
        let (kind, digest) = rest.split_once(' ').ok_or("candidate_apply_identity")?;
        if kind == "tree" {
            return Ok(None);
        }
        if kind != "blob"
            || !matches!(mode, "100644" | "100755" | "120000")
            || !valid_object(digest)
        {
            return Err("candidate_apply_identity");
        }
        Ok(Some(entry.into()))
    }

    fn workspace_entry(&self, root: &Path, path: &str, stop: &Cancel) -> Result<Option<String>> {
        let (entry, file) = inspect_input(root, path).map_err(|_| "candidate_apply_conflict")?;
        let hash = |input| {
            command(
                &self.path,
                &["hash-object", "--no-filters", "--stdin"],
                Some(input),
                stop,
            )
        };
        let (mode, digest) = if let Some(target) = entry.link {
            (
                "120000",
                object_id(input_command(target.as_os_str().as_bytes(), hash)?)?,
            )
        } else if let Some(file) = file {
            let mode = if entry.executable { "100755" } else { "100644" };
            (mode, object_id(hash(file)?)?)
        } else {
            return Ok(None);
        };
        Ok(Some(format!("{mode} blob {digest}")))
    }

    pub fn local_branch(&self, frozen: &Frozen, stop: &Cancel) -> Result<()> {
        if self.whitespace_finding(frozen, stop)?.is_some() {
            return Err("candidate_diff_check");
        }
        self.check_candidate_parent(&frozen.commit, stop)?;
        if let Ok(branch) = command(
            &self.path,
            &["rev-parse", "--verify", "refs/heads/ansa-result"],
            None,
            stop,
        ) {
            return if object_id(branch)? == frozen.commit {
                Ok(())
            } else {
                Err("worktree_branch_conflict")
            };
        }
        command(
            &self.path,
            &[
                "update-ref",
                "refs/heads/ansa-result",
                &frozen.commit,
                &"0".repeat(frozen.commit.len()),
            ],
            None,
            stop,
        )?;
        Ok(())
    }

    pub(crate) fn frozen_view(
        &self,
        frozen: &Frozen,
        number: u8,
        plan: &str,
        stop: &Cancel,
    ) -> Result<PathBuf> {
        let storage = self.path.parent().ok_or("worktree_storage")?;
        self.frozen_view_named(
            frozen,
            &format!("verification-{number}"),
            plan,
            storage.join(format!("review-{number}")).exists(),
            stop,
        )
    }

    pub(crate) fn frozen_view_named(
        &self,
        frozen: &Frozen,
        name: &str,
        plan: &str,
        referenced: bool,
        stop: &Cancel,
    ) -> Result<PathBuf> {
        let storage = self.path.parent().ok_or("worktree_storage")?;
        self.frozen_view_in(frozen, storage, name, plan, referenced, stop)
    }

    pub(crate) fn frozen_view_in(
        &self,
        frozen: &Frozen,
        storage: &Path,
        name: &str,
        plan: &str,
        referenced: bool,
        stop: &Cancel,
    ) -> Result<PathBuf> {
        let path = storage.join(name);
        if path.exists() && !path.join("ansa-candidate.diff").exists() && !referenced {
            let retained = storage.join(format!("interrupted-{name}"));
            if retained.exists() {
                return Err("candidate_view_incomplete");
            }
            fs::rename(&path, retained).map_err(|_| "candidate_view_incomplete")?;
        }
        let reopened = path.exists();
        if referenced && !reopened {
            return Err("candidate_view_missing");
        }
        let dir = if reopened {
            local_fs::private_directory(&path)
        } else {
            local_fs::create_private_leaf(&path)
        }
        .map_err(|_| "candidate_view")?;
        let checkout = path.join("checkout");
        if reopened {
            let (names, more) = local::names(&dir, 3).map_err(|_| "candidate_view")?;
            if more
                || names.len() != 3
                || !names.iter().all(|name| {
                    name == "checkout"
                        || name == "ansa-candidate.diff"
                        || name == "approved-plan.json"
                })
                || local::read(&dir, "ansa-candidate.diff", GIT_OUTPUT)
                    .map_err(|_| "candidate_view")?
                    .as_deref()
                    != Some(frozen.diff.as_bytes())
                || local::read(&dir, "approved-plan.json", 64 * 1024)
                    .map_err(|_| "candidate_view")?
                    .as_deref()
                    != Some(plan.as_bytes())
            {
                return Err("candidate_view_changed");
            }
            local_fs::private_directory(&checkout).map_err(|_| "candidate_view")?;
        } else {
            local_fs::create_private_leaf(&checkout).map_err(|_| "candidate_view")?;
        }
        let mut files = Vec::new();
        let mut objects = String::new();
        git_records(
            &self.path,
            &["ls-tree", "-r", "-z", &frozen.commit],
            stop,
            |row| {
                let (metadata, filename) = row.split_once('\t').ok_or("candidate_tree")?;
                let (mode, id) = metadata.split_once(" blob ").ok_or("candidate_tree")?;
                if !matches!(mode, "100644" | "100755" | "120000")
                    || !valid_object(id)
                    || !super::plan::valid_path(filename)
                {
                    return Err("candidate_tree");
                }
                files.push((filename.to_owned(), id.to_owned(), mode.to_owned()));
                objects.push_str(id);
                objects.push('\n');
                Ok(())
            },
        )?;
        let input = local::anonymous_input(objects.as_bytes()).map_err(|_| "worktree_git_input")?;
        let (mut expected, status) = git::stream(
            &self.path,
            &["cat-file", "--batch"],
            Some(input),
            GIT_TIMEOUT,
            stop,
            |blobs| {
                let mut expected = BTreeSet::new();
                let mut header = String::new();
                for (name, id, mode) in files {
                    stop.check()?;
                    header.clear();
                    blobs
                        .read_line(&mut header)
                        .map_err(|_| "candidate_blob_read")?;
                    let size = header
                        .strip_prefix(&format!("{id} blob "))
                        .and_then(|size| size.strip_suffix('\n'))
                        .and_then(|size| size.parse::<u64>().ok())
                        .ok_or("candidate_blob_read")?;
                    verify_or_create_blob(&checkout, &name, &mode, size, blobs, reopened, stop)?;
                    let mut delimiter = [0u8];
                    blobs
                        .read_exact(&mut delimiter)
                        .map_err(|_| "candidate_blob_read")?;
                    if delimiter[0] != b'\n' {
                        return Err("candidate_blob_read");
                    }
                    if reopened {
                        expected.insert(name);
                    }
                }
                if !blobs
                    .fill_buf()
                    .map_err(|_| "candidate_blob_read")?
                    .is_empty()
                {
                    return Err("candidate_blob_read");
                }
                Ok(expected)
            },
        )?;
        if !status.success() {
            return Err("candidate_blob_read");
        }
        if reopened {
            check_view_files(&checkout, &mut expected, stop)?;
        } else {
            local::create(&dir, "approved-plan.json", plan.as_bytes())
                .map_err(|_| "candidate_view")?;
            local::create(&dir, "ansa-candidate.diff", frozen.diff.as_bytes())
                .map_err(|_| "candidate_view")?;
        }
        Ok(path)
    }

    pub(crate) fn failed_checks(
        view: &Path,
        checks: &[super::plan::Check],
        stop: &Cancel,
    ) -> Result<Vec<String>> {
        let mut failures = Vec::new();
        for check in checks {
            stop.check()?;
            let path = view.join("checkout").join(&check.path);
            let matched = match open_source(&path)? {
                Some(file) => contains_text(file, &check.contains, stop)?,
                None => false,
            };
            if !matched {
                failures.push(format!(
                    "В {} не найдена согласованная строка {}",
                    check.path, check.contains
                ));
            }
        }
        Ok(failures)
    }

    fn materialize(
        root: &Path,
        path: &Path,
        parent: &File,
        head: &str,
        inputs: BTreeSet<String>,
        excluded: &[PathBuf],
        stop: &Cancel,
    ) -> Result<String> {
        let mut files = Vec::with_capacity(inputs.len());
        for relative in &inputs {
            stop.check()?;
            files.push(copy_input(root, path, relative, stop)?);
        }
        if file_names(root, excluded, stop)? != inputs
            || object_id(command(
                root,
                &["rev-parse", "--verify", "HEAD^{commit}"],
                None,
                stop,
            )?)? != head
        {
            return Err("worktree_source_changed");
        }
        check_inputs(root, &files, stop)?;
        let tree = write_snapshot_tree(path, &files, stop)?;
        let baseline = object_id(command(
            path,
            &[
                "-c",
                "user.name=ansa",
                "-c",
                "user.email=ansa@localhost",
                "-c",
                "commit.gpgsign=false",
                "commit-tree",
                &tree,
                "-m",
                "Capture orchestration inputs",
            ],
            None,
            stop,
        )?)?;
        command(path, &["update-ref", "HEAD", &baseline], None, stop)?;
        parent.sync_all().map_err(|_| "worktree_storage")?;
        Ok(baseline)
    }
}

fn check_view_files(root: &Path, expected: &mut BTreeSet<String>, stop: &Cancel) -> Result<()> {
    let mut pending = vec![root.to_owned()];
    while let Some(path) = pending.pop() {
        for child in fs::read_dir(path).map_err(|_| "candidate_view")? {
            stop.check()?;
            let child = child.map_err(|_| "candidate_view")?;
            let path = child.path();
            let relative = path
                .strip_prefix(root)
                .ok()
                .and_then(Path::to_str)
                .ok_or("candidate_view_changed")?;
            let kind = child.file_type().map_err(|_| "candidate_view")?;
            if kind.is_dir()
                && expected
                    .range(format!("{relative}/")..)
                    .next()
                    .is_some_and(|name| Path::new(name).starts_with(relative))
            {
                pending.push(path);
            } else if !(kind.is_file() || kind.is_symlink()) || !expected.remove(relative) {
                return Err("candidate_view_changed");
            }
        }
    }
    if !expected.is_empty() {
        return Err("candidate_view_changed");
    }
    Ok(())
}

fn check_inputs(root: &Path, files: &[InputFile], stop: &Cancel) -> Result<()> {
    for entry in files {
        stop.check()?;
        let current = inspect_input(root, &entry.relative)?.0;
        if current.identity != entry.identity || current.link != entry.link {
            return Err("worktree_source_changed");
        }
    }
    Ok(())
}

fn write_snapshot_tree(path: &Path, files: &[InputFile], stop: &Cancel) -> Result<String> {
    command(path, &["read-tree", "--empty"], None, stop)?;
    let mut index = Vec::new();
    let mut paths = String::new();
    let mut regular = Vec::new();
    for entry in files {
        if let Some(link) = &entry.link {
            let id = object_id(input_command(link.as_os_str().as_bytes(), |input| {
                command(path, &["hash-object", "-w", "--stdin"], Some(input), stop)
            })?)?;
            write!(index, "120000 {id}\t{}\0", entry.relative).map_err(|_| "worktree_index")?;
        } else if entry.identity.is_some() {
            paths.push_str("./");
            paths.push_str(&entry.relative);
            paths.push('\n');
            regular.push(entry);
        }
    }
    if !regular.is_empty() {
        let input = local::anonymous_input(paths.as_bytes()).map_err(|_| "worktree_git_input")?;
        let (_, status) = git::stream(
            path,
            &[
                "-c",
                "core.fsync=all",
                "hash-object",
                "-w",
                "--no-filters",
                "--stdin-paths",
            ],
            Some(input),
            GIT_TIMEOUT,
            stop,
            |out| {
                let mut line = String::new();
                for entry in regular {
                    line.clear();
                    out.read_line(&mut line)
                        .map_err(|_| "worktree_git_object")?;
                    let id = line
                        .strip_suffix('\n')
                        .filter(|id| valid_object(id))
                        .ok_or("worktree_git_object")?;
                    let mode = if entry.executable { "100755" } else { "100644" };
                    write!(index, "{mode} {id}\t{}\0", entry.relative)
                        .map_err(|_| "worktree_index")?;
                }
                if !out
                    .fill_buf()
                    .map_err(|_| "worktree_git_object")?
                    .is_empty()
                {
                    return Err("worktree_git_object");
                }
                Ok(())
            },
        )?;
        if !status.success() {
            return Err("worktree_git_object");
        }
    }
    if !index.is_empty() {
        input_command(&index, |input| {
            command(
                path,
                &["update-index", "-z", "--index-info"],
                Some(input),
                stop,
            )
        })?;
    }
    object_id(command(path, &["write-tree"], None, stop)?)
}

fn file_names(root: &Path, excluded: &[PathBuf], stop: &Cancel) -> Result<BTreeSet<String>> {
    let mut names = BTreeSet::new();
    git_records(
        root,
        &[
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ],
        stop,
        |path| {
            if local_fs::protected_path(Path::new(path))
                || excluded
                    .iter()
                    .any(|prefix| root.join(path).starts_with(prefix))
            {
                return Ok(());
            }
            if !super::plan::valid_path(path) {
                return Err("worktree_path_scope");
            }
            names.insert(path.to_owned());
            Ok(())
        },
    )?;
    Ok(names)
}

fn git_records(
    root: &Path,
    args: &[&str],
    stop: &Cancel,
    mut visit: impl FnMut(&str) -> Result<()>,
) -> Result<()> {
    let (_, status) = git::stream(root, args, None, GIT_TIMEOUT, stop, |out| {
        let mut field = Vec::new();
        loop {
            field.clear();
            if out
                .read_until(0, &mut field)
                .map_err(|_| "worktree_git_encoding")?
                == 0
            {
                return Ok(());
            }
            let row = field.strip_suffix(&[0]).ok_or("worktree_git_encoding")?;
            visit(std::str::from_utf8(row).map_err(|_| "worktree_path_encoding")?)?;
        }
    })?;
    status.success().then_some(()).ok_or("worktree_git_failed")
}

fn open_source(path: &Path) -> Result<Option<File>> {
    match local_fs::open_nofollow(path, local::read_flags()) {
        Ok(file) if local_fs::regular_single(&file).map_err(|_| "worktree_file_type")? => {
            Ok(Some(file))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        _ => Err("worktree_file_type"),
    }
}

/// Only recreate links whose resolution stays inside the isolated checkout. Leading
/// parent components are relative to the link's real parent; an internal `..` could
/// follow a preceding symlink first, so cannot be normalized safely.
fn validate_link(relative: &str, link: &Path) -> Result<()> {
    let mut parents = Path::new(relative)
        .parent()
        .ok_or("worktree_link_scope")?
        .components()
        .count();
    let mut normal = false;
    for part in link.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir if !normal && parents > 0 => parents -= 1,
            Component::Normal(name)
                if name != ".git" && !local_fs::protected_path(Path::new(name)) =>
            {
                normal = true
            }
            _ => return Err("worktree_link_scope"),
        }
    }
    Ok(())
}

fn inspect_input(root: &Path, relative: &str) -> Result<(InputFile, Option<File>)> {
    let path = root.join(relative);
    let mut entry = InputFile {
        relative: relative.into(),
        identity: None,
        executable: false,
        link: None,
    };
    match open_source(&path) {
        Ok(Some(file)) => {
            entry.identity = Some(ReadIdentity::capture(&file).map_err(|_| "worktree_file_read")?);
            entry.executable =
                file.metadata().map_err(|_| "worktree_file_type")?.mode() & 0o111 != 0;
            Ok((entry, Some(file)))
        }
        Ok(None) => Ok((entry, None)),
        Err(code) => {
            let link = local_fs::read_link_nofollow(&path).map_err(|_| code)?;
            validate_link(relative, &link)?;
            entry.link = Some(link);
            Ok((entry, None))
        }
    }
}

fn copy_input(root: &Path, checkout: &Path, relative: &str, stop: &Cancel) -> Result<InputFile> {
    let (entry, source) = inspect_input(root, relative)?;
    if source.is_none() && entry.link.is_none() {
        return Ok(entry);
    }
    let target = checkout.join(relative);
    fs::create_dir_all(target.parent().ok_or("worktree_path_scope")?)
        .map_err(|_| "worktree_directory_create")?;
    if let Some(link) = &entry.link {
        symlink(link, &target).map_err(|_| "worktree_file_copy")?;
    } else if let Some(mut source) = source {
        let mut dest = File::options()
            .write(true)
            .create_new(true)
            .mode(if entry.executable { 0o700 } else { 0o600 })
            .open(&target)
            .map_err(|_| "worktree_file_create")?;
        let identity = entry.identity.as_ref().ok_or("worktree_file_read")?;
        copy_bytes(&mut source, &mut dest, identity.size(), stop)?;
        if ReadIdentity::capture(&source).as_ref().ok() != Some(identity) {
            return Err("worktree_source_changed");
        }
        dest.sync_all().map_err(|_| "worktree_file_copy")?;
    }
    Ok(entry)
}

fn copy_bytes(
    mut input: impl Read,
    mut dest: impl Write,
    mut remaining: u64,
    stop: &Cancel,
) -> Result<()> {
    let mut block = [0u8; 64 * 1024];
    while remaining > 0 {
        stop.check()?;
        let count = remaining.min(block.len() as u64) as usize;
        input
            .read_exact(&mut block[..count])
            .map_err(|_| "worktree_file_read")?;
        dest.write_all(&block[..count])
            .map_err(|_| "worktree_file_copy")?;
        remaining -= count as u64;
    }
    Ok(())
}

/// Validate the complete UTF-8 file while retaining only enough text for a
/// match or a partial character at a buffer boundary.
fn contains_text(mut input: impl Read, needle: &str, stop: &Cancel) -> Result<bool> {
    let mut bytes = vec![0; 64 * 1024 + needle.len() + 4];
    let mut retained = 0;
    let mut found = false;
    loop {
        stop.check()?;
        let count = input
            .read(&mut bytes[retained..])
            .map_err(|_| "candidate_check_file")?;
        let end = retained + count;
        let valid = match std::str::from_utf8(&bytes[..end]) {
            Ok(text) => text,
            Err(error) if error.error_len().is_none() && count != 0 => {
                std::str::from_utf8(&bytes[..error.valid_up_to()])
                    .map_err(|_| "candidate_check_file")?
            }
            Err(_) => return Err("candidate_check_file"),
        };
        found = found || valid.contains(needle);
        if count == 0 {
            return Ok(found);
        }
        let start = if found {
            valid.len()
        } else {
            valid.ceil_char_boundary(valid.len().saturating_sub(needle.len().saturating_sub(1)))
        };
        bytes.copy_within(start..end, 0);
        retained = end - start;
    }
}

fn verify_or_create_blob(
    checkout: &Path,
    name: &str,
    mode: &str,
    size: u64,
    blobs: &mut dyn BufRead,
    reopened: bool,
    stop: &Cancel,
) -> Result<()> {
    let target = checkout.join(name);
    if !reopened {
        fs::create_dir_all(target.parent().ok_or("candidate_tree")?)
            .map_err(|_| "candidate_view")?;
    }
    if mode == "120000" {
        // Linux readlink/symlink uses a single PATH_MAX-sized target. A bogus
        // larger object must not allocate an arbitrary blob as a path.
        if size > 4096 {
            return Err("worktree_link_scope");
        }
        let mut text = vec![0; size as usize];
        blobs
            .read_exact(&mut text)
            .map_err(|_| "candidate_blob_read")?;
        let value = Path::new(std::ffi::OsStr::from_bytes(&text));
        validate_link(name, value)?;
        if reopened {
            if local_fs::read_link_nofollow(&target).ok().as_deref() != Some(value) {
                return Err("candidate_view_changed");
            }
        } else {
            symlink(value, target).map_err(|_| "candidate_view")?;
        }
    } else if reopened {
        let mut old = open_source(&target)?.ok_or("candidate_view_changed")?;
        let meta = old.metadata().map_err(|_| "candidate_view")?;
        if meta.len() != size || (meta.mode() & 0o111 != 0) != (mode == "100755") {
            return Err("candidate_view_changed");
        }
        let mut block = [0u8; 64 * 1024];
        let mut left = size;
        while left > 0 {
            stop.check()?;
            let bytes = blobs.fill_buf().map_err(|_| "candidate_blob_read")?;
            if bytes.is_empty() {
                return Err("candidate_blob_read");
            }
            let n = left.min(bytes.len().min(block.len()) as u64) as usize;
            old.read_exact(&mut block[..n])
                .map_err(|_| "candidate_view_changed")?;
            if bytes[..n] != block[..n] {
                return Err("candidate_view_changed");
            }
            blobs.consume(n);
            left -= n as u64;
        }
    } else {
        let mut f = File::options()
            .write(true)
            .create_new(true)
            .mode(if mode == "100755" { 0o700 } else { 0o600 })
            .open(&target)
            .map_err(|_| "candidate_view")?;
        copy_bytes(blobs, &mut f, size, stop)?;
        f.sync_all().map_err(|_| "candidate_view")?;
    }
    Ok(())
}

fn input_command(data: &[u8], execute: impl FnOnce(File) -> Result<Vec<u8>>) -> Result<Vec<u8>> {
    local::anonymous_input(data)
        .map_err(|_| "worktree_git_input")
        .and_then(execute)
}

fn command(cwd: &Path, args: &[&str], input: Option<File>, stop: &Cancel) -> Result<Vec<u8>> {
    let mut durable = vec!["-c", "core.fsync=all"];
    durable.extend_from_slice(args);
    match git::run(cwd, &durable, input, GIT_OUTPUT, GIT_TIMEOUT, stop)? {
        GitOutput::Success(data) => Ok(data),
        GitOutput::Failure => Err("worktree_git_failed"),
        GitOutput::TooLarge => Err("worktree_git_output_limit"),
        GitOutput::Missing => Err("worktree_git_unavailable"),
    }
}

fn line(data: Vec<u8>) -> Result<String> {
    let line = String::from_utf8(data).map_err(|_| "worktree_git_encoding")?;
    let value = line.strip_suffix('\n').ok_or("worktree_git_encoding")?;
    if value.is_empty() || value.chars().any(char::is_control) {
        return Err("worktree_git_encoding");
    }
    Ok(value.into())
}

fn object_id(data: Vec<u8>) -> Result<String> {
    let value = line(data)?;
    if !valid_object(&value) {
        return Err("worktree_git_object");
    }
    Ok(value)
}

fn valid_object(value: &str) -> bool {
    matches!(value.len(), 40 | 64)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Fixture(PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn streamed_content_checks_preserve_utf8_and_cross_chunk_matches() {
        let stop = Cancel::default();
        let needle = "x→y";
        let mut text = vec![b'a'; 64 * 1024 + needle.len() + 2];
        text.extend_from_slice(needle.as_bytes());
        assert!(contains_text(text.as_slice(), needle, &stop).unwrap());
        assert!(!contains_text(text.as_slice(), "missing", &stop).unwrap());
        text.push(0xff);
        assert_eq!(
            contains_text(text.as_slice(), needle, &stop),
            Err("candidate_check_file")
        );
    }

    #[test]
    fn a_small_repair_in_a_large_checkout_keeps_links_and_can_fix_whitespace() {
        let root = Fixture(
            std::env::temp_dir().join(format!("ansa-large-worktree-{}", std::process::id())),
        );
        local_fs::create_private_leaf(&root.0).unwrap();
        let repo = root.0.join("source");
        let storage = root.0.join("storage");
        local_fs::create_private_leaf(&repo).unwrap();
        local_fs::create_private_leaf(&storage).unwrap();
        let stop = Cancel::default();
        command(&repo, &["init", "--quiet"], None, &stop).unwrap();
        command(
            &repo,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=f@localhost",
                "commit",
                "--allow-empty",
                "-qm",
                "fixture",
            ],
            None,
            &stop,
        )
        .unwrap();
        let large = File::create(repo.join("large.bin")).unwrap();
        // Above both former global byte ceilings, without making a large Git fixture.
        large.set_len(128 * 1024 * 1024 + 1).unwrap();
        fs::create_dir(repo.join("files")).unwrap();
        for id in 0..4096 {
            File::create(repo.join(format!("files/{id}"))).unwrap();
        }
        fs::write(repo.join("README.md"), "original\n").unwrap();
        symlink("../README.md", repo.join("files/readme")).unwrap();
        let worktree = Worktree::capture(&repo, &storage, &[], &stop).unwrap();
        assert_eq!(
            local_fs::read_link_nofollow(&worktree.path.join("files/readme")).unwrap(),
            Path::new("../README.md")
        );
        let mode = command(
            worktree.path(),
            &["ls-tree", "HEAD", "files/readme"],
            None,
            &stop,
        )
        .unwrap();
        assert!(mode.starts_with(b"120000 blob "));
        fs::write(worktree.path.join("README.md"), "changed \n").unwrap();
        let scope = ["README.md".to_string()];
        let first = worktree.candidate(0, &scope, &stop).unwrap();
        let issue = worktree.whitespace_finding(&first, &stop).unwrap().unwrap();
        assert!(issue.contains("README.md:1:"), "{issue}");
        assert_eq!(
            worktree.local_branch(&first, &stop),
            Err("candidate_diff_check")
        );
        fs::write(worktree.path.join("README.md"), "changed\n").unwrap();
        let repaired = worktree.candidate(1, &scope, &stop).unwrap();
        assert_eq!(worktree.whitespace_finding(&repaired, &stop).unwrap(), None);
        let view = worktree.frozen_view(&repaired, 1, "{}", &stop).unwrap();
        let checkout = view.join("checkout");
        assert_eq!(
            fs::metadata(checkout.join("large.bin")).unwrap().len(),
            128 * 1024 * 1024 + 1
        );
        assert_eq!(
            fs::read(checkout.join("files/readme")).unwrap(),
            b"changed\n"
        );
        assert_eq!(
            worktree.frozen_view(&repaired, 1, "{}", &stop).unwrap(),
            view
        );
        fs::remove_file(checkout.join("files/readme")).unwrap();
        symlink("different", checkout.join("files/readme")).unwrap();
        assert_eq!(
            worktree.frozen_view(&repaired, 1, "{}", &stop),
            Err("candidate_view_changed")
        );
        symlink("../../outside", repo.join("files/outside")).unwrap();
        assert!(matches!(
            inspect_input(&repo, "files/outside"),
            Err("worktree_link_scope")
        ));
    }
    #[test]
    fn baseline_contains_dirty_files_and_leaves_source_head_and_index_unchanged() {
        let root = Fixture(
            std::env::temp_dir().join(format!("ansa-dirty-worktree-{}", std::process::id())),
        );
        local_fs::create_private_leaf(&root.0).unwrap();
        let repo = root.0.join("source");
        let storage = root.0.join("storage");
        local_fs::create_private_leaf(&repo).unwrap();
        local_fs::create_private_leaf(&storage).unwrap();
        let stop = Cancel::default();
        let git = |directory: &Path, args: &[&str]| command(directory, args, None, &stop).unwrap();
        git(&repo, &["init", "--quiet"]);
        fs::write(repo.join(".gitignore"), "scratch\n").unwrap();
        fs::write(repo.join("report"), "HEAD version\n").unwrap();
        fs::write(repo.join("removed"), "old file\n").unwrap();
        git(&repo, &["add", "--", ".gitignore", "report", "removed"]);
        git(
            &repo,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@localhost",
                "commit",
                "-qm",
                "fixture",
            ],
        );
        let head = git(&repo, &["rev-parse", "HEAD"]);
        fs::write(repo.join("report"), "staged edit\n").unwrap();
        git(&repo, &["add", "--", "report"]);
        fs::write(repo.join("report"), "working edit\n").unwrap();
        fs::remove_file(repo.join("removed")).unwrap();
        fs::write(repo.join("new tool"), "untracked input\n").unwrap();
        fs::set_permissions(repo.join("new tool"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(repo.join("scratch"), "ignored\n").unwrap();
        fs::create_dir(repo.join("private-state")).unwrap();
        fs::write(repo.join("private-state/marker"), "synthetic local state\n").unwrap();
        for scratch in [
            "snapshot-index",
            "snapshot-paths.pending",
            "snapshot.json.pending",
        ] {
            File::options()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(storage.join(scratch))
                .unwrap();
        }
        let before = git(&repo, &["status", "--short"]);

        let worktree =
            Worktree::capture(&repo, &storage, &[repo.join("private-state")], &stop).unwrap();
        assert_eq!(format!("{}\n", worktree.source_head()).as_bytes(), head);
        let private_blob = line(git(worktree.path(), &["rev-parse", "HEAD:report"])).unwrap();
        assert!(command(&repo, &["cat-file", "-e", &private_blob], None, &stop).is_err());
        assert!(command(&repo, &["cat-file", "-e", worktree.baseline()], None, &stop).is_err());
        assert_eq!(
            git(worktree.path(), &["rev-list", "--count", "HEAD"]),
            b"1\n"
        );
        assert_eq!(
            git(worktree.path(), &["show", "HEAD:report"]),
            b"working edit\n"
        );
        assert_eq!(
            git(worktree.path(), &["show", "HEAD:new tool"]),
            b"untracked input\n"
        );
        assert!(!worktree.path().join("removed").exists());
        assert!(!worktree.path().join("scratch").exists());
        assert!(!worktree.path().join("private-state").exists());
        assert_eq!(
            fs::metadata(worktree.path().join("new tool"))
                .unwrap()
                .mode()
                & 0o111,
            0o100
        );
        assert_eq!(git(worktree.path(), &["status", "--short"]), b"");
        assert_eq!(git(&repo, &["rev-parse", "HEAD"]), head);
        assert_eq!(git(&repo, &["show", ":report"]), b"staged edit\n");
        assert_eq!(git(&repo, &["status", "--short"]), before);

        fs::write(worktree.path().join("report"), "agent edit\n").unwrap();
        let diff = git(
            worktree.path(),
            &["diff", worktree.baseline(), "--", "report"],
        );
        let diff = std::str::from_utf8(&diff).unwrap();
        assert!(diff.contains("-working edit") && diff.contains("+agent edit"));
        assert!(!diff.contains("HEAD version") && !diff.contains("staged edit"));
        assert!(matches!(
            worktree.freeze(&["new tool".into()], &stop),
            Err("worktree_change_outside_approval")
        ));
        File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(storage.join("candidate-0.pending"))
            .unwrap();
        let frozen = worktree.candidate(0, &["report".into()], &stop).unwrap();
        assert!(frozen.diff().contains("-working edit\n+agent edit"));
        fs::write(worktree.path().join("report"), "later edit\n").unwrap();
        worktree.local_branch(&frozen, &stop).unwrap();
        assert_eq!(
            git(worktree.path(), &["show", "ansa-result:report"]),
            b"agent edit\n"
        );
        assert_eq!(git(&repo, &["status", "--short"]), before);

        let apply = |patch: &[u8]| {
            input_command(patch, |input| {
                command(&repo, &["apply", "--no-index", "-"], Some(input), &stop)
            })
            .map(|_| ())
        };
        fs::write(repo.join("report"), "concurrent user edit\n").unwrap();
        assert_eq!(
            worktree.apply_candidate(&repo, &frozen, &stop, Some(apply)),
            Err("candidate_apply_conflict")
        );
        assert_eq!(
            fs::read(repo.join("report")).unwrap(),
            b"concurrent user edit\n"
        );
        assert!(!storage.join("apply-intent").exists());

        fs::write(repo.join("report"), "working edit\n").unwrap();
        worktree
            .apply_candidate(&repo, &frozen, &stop, Some(apply))
            .unwrap();
        assert_eq!(fs::read(repo.join("report")).unwrap(), b"agent edit\n");
        assert_eq!(git(&repo, &["show", ":report"]), b"staged edit\n");
        assert_eq!(git(&repo, &["rev-parse", "HEAD"]), head);
        fs::write(repo.join("report"), "new user edit\n").unwrap();
        worktree
            .apply_candidate(&repo, &frozen, &stop, Some(apply))
            .unwrap();
        assert_eq!(fs::read(repo.join("report")).unwrap(), b"new user edit\n");
    }
}
