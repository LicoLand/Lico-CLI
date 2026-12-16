use super::{ConversationStore, EventKind, EventPartKind, optional_str, part, required_str};
use anyhow::{Result, anyhow, ensure};
use licoup_foundation::platform::{
    paths::portable_data_dir, process_supervisor::configure_untrusted_agent_command,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::fs::{self, File};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Sandbox {
    sandbox_id: String,
    conversation_id: Option<String>,
    specialist: Option<String>,
    repo_root: PathBuf,
    source_directory: PathBuf,
    worktree_root: PathBuf,
    pub(super) working_directory: String,
    baseline_commit: String,
    allowed_paths: Vec<String>,
    promoted: bool,
    #[serde(default)]
    verified_tree: Option<String>,
    #[serde(skip)]
    lock: Option<File>,
}

fn git(cwd: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(cwd).env("GIT_OPTIONAL_LOCKS", "0");
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_PREFIX",
        "GIT_EXTERNAL_DIFF",
    ] {
        cmd.env_remove(key);
    }
    cmd
}

fn run(cmd: &mut Command) -> Result<Vec<u8>> {
    let result = cmd.output().map_err(|_| anyhow!("git_execution_failed"))?;
    ensure!(result.status.success(), "git_command_failed");
    Ok(result.stdout)
}

fn git_text(cwd: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8(run(git(cwd).args(args))?)
        .map_err(|_| anyhow!("sandbox_path_encoding_invalid"))?
        .trim_end_matches(['\n', '\r'])
        .to_owned())
}

// A private copy of the index keeps staged additions (even force-added files)
// tracked without staging or refreshing anything in the source checkout.
fn snapshot_tree(root: &Path, scratch: &Path) -> Result<String> {
    let dir = tempfile::tempdir_in(scratch)?;
    let index = dir.path().join("index");
    let source = git_text(
        root,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
    )?;
    if Path::new(&source).is_file() {
        fs::copy(source, &index)?;
    }
    run(git(root)
        .env("GIT_INDEX_FILE", &index)
        .args(["add", "-A", "--", "."]))?;
    let tree = run(git(root).env("GIT_INDEX_FILE", index).arg("write-tree"))?;
    Ok(String::from_utf8(tree)?.trim().to_owned())
}

// SQLite owns the adoption record. Replaying that record after commit also
// repairs an interrupted rename without making the database depend on disk I/O.
pub(in super::super) fn reconcile_sandboxes(home: &Path, store: &ConversationStore) {
    let root = home.join("sandboxes");
    if root.is_symlink() || !root.is_dir() {
        return;
    }
    let Ok(sources) = store.consolidated_room_sources() else {
        return;
    };
    if sources.is_empty() {
        return;
    }
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let dir = entry.path();
        let file = dir.join("manifest.json");
        let lock = dir.join("lock");
        if !file.symlink_metadata().is_ok_and(|meta| meta.is_file()) || lock.is_symlink() {
            continue;
        }
        let _lock = if lock.exists() {
            let Ok(file) = File::open(lock) else { continue };
            if file.try_lock().is_err() {
                continue;
            }
            Some(file)
        } else {
            None
        };
        let Some(mut value) = fs::read(&file)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        else {
            continue;
        };
        if value["conversationId"]
            .as_str()
            .is_some_and(|id| sources.iter().any(|source| source == id))
        {
            value["conversationId"] = json!(licoup_conversation::DEFAULT_LOCAL_AGENT_GROUP_ID);
            if let Ok(tmp) = tempfile::NamedTempFile::new_in(&dir)
                && serde_json::to_writer(&tmp, &value).is_ok()
            {
                let _ = tmp.persist(file);
            }
        }
    }
}

fn root_dir() -> Result<PathBuf> {
    let home = portable_data_dir()?.canonicalize()?;
    let root = home.join("sandboxes");
    ensure!(!root.is_symlink(), "sandbox_unsafe_symlink");
    fs::create_dir_all(&root)?;
    Ok(root)
}

fn save(manifest: &Sandbox) -> Result<()> {
    let dir = root_dir()?.join(&manifest.sandbox_id);
    let tmp = tempfile::NamedTempFile::new_in(&dir)?;
    serde_json::to_writer(&tmp, manifest)?;
    tmp.persist(dir.join("manifest.json"))?;
    Ok(())
}

fn load(id: &str, exclusive: bool) -> Result<Sandbox> {
    ensure!(
        uuid::Uuid::parse_str(id).is_ok_and(|uuid| uuid.simple().to_string() == id),
        "invalid_sandbox_id"
    );
    let dir = root_dir()?.join(id);
    let path = dir.join("manifest.json");
    ensure!(
        !dir.is_symlink() && !path.is_symlink(),
        "sandbox_unsafe_symlink"
    );
    let lock = if exclusive {
        let file = File::open(dir.join("lock")).map_err(|_| anyhow!("sandbox_not_found"))?;
        file.try_lock().map_err(|_| anyhow!("sandbox_busy"))?;
        Some(file)
    } else {
        None
    };
    let bytes = fs::read(path).map_err(|_| anyhow!("sandbox_not_found"))?;
    let mut manifest: Sandbox =
        serde_json::from_slice(&bytes).map_err(|_| anyhow!("sandbox_manifest_corrupt"))?;
    manifest.lock = lock;
    let tree = dir.join("worktree");
    let prefix = manifest
        .source_directory
        .strip_prefix(&manifest.repo_root)
        .map_err(|_| anyhow!("sandbox_manifest_corrupt"))?;
    ensure!(
        manifest.sandbox_id == id
            && manifest.worktree_root == tree
            && manifest.baseline_commit.len() >= 40
            && manifest
                .baseline_commit
                .bytes()
                .all(|b| b.is_ascii_hexdigit())
            && prefix
                .components()
                .all(|c| matches!(c, Component::Normal(_)))
            && Path::new(&manifest.working_directory) == tree.join(prefix),
        "sandbox_manifest_corrupt"
    );
    ensure!(
        tree.is_dir() && tree.canonicalize()? == tree && !tree.join(".git").is_symlink(),
        "sandbox_worktree_missing"
    );
    Ok(manifest)
}

pub(super) fn list_sandboxes(filter: Option<&str>) -> Result<Vec<Value>> {
    let mut result = Vec::new();
    for entry in fs::read_dir(root_dir()?)?.flatten() {
        let Ok(m) = load(&entry.file_name().to_string_lossy(), false) else {
            continue;
        };
        if filter.is_some() && filter != m.conversation_id.as_deref() {
            continue;
        }
        result.push(json!({"sandboxId":m.sandbox_id,"conversationId":m.conversation_id,"specialist":m.specialist,"allowedPaths":m.allowed_paths,"workingDirectory":m.working_directory,"promoted":m.promoted}));
    }
    Ok(result)
}

fn unsafe_links(root: &Path) -> Result<Vec<String>> {
    let mut pending = vec![root.to_path_buf()];
    let mut violations = Vec::new();
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let kind = entry.file_type()?;
            if kind.is_symlink() {
                if fs::read_link(&path)?.is_absolute()
                    || !path.canonicalize().is_ok_and(|p| p.starts_with(root))
                {
                    violations.push(format!(
                        "unsafe_symlink:{}",
                        path.strip_prefix(root)?.display()
                    ));
                }
            } else if kind.is_dir() && entry.file_name() != ".git" {
                pending.push(path);
            }
        }
    }
    Ok(violations)
}

fn scoped(object: &Map<String, Value>) -> Result<Sandbox> {
    let manifest = load(required_str(object, "sandboxId")?, true)?;
    if let Some(conversation) = optional_str(object, "conversationId") {
        ensure!(
            manifest.conversation_id.as_deref() == Some(conversation),
            "sandbox_conversation_mismatch"
        );
    }
    Ok(manifest)
}

pub(super) fn for_summon(object: &Map<String, Value>) -> Result<Sandbox> {
    let manifest = scoped(object)?;
    ensure!(!manifest.promoted, "sandbox_already_promoted");
    let cwd = Path::new(&manifest.working_directory);
    ensure!(
        cwd.is_dir()
            && cwd.canonicalize()? == cwd
            && unsafe_links(&manifest.worktree_root)?.is_empty(),
        "sandbox_unsafe_symlink"
    );
    Ok(manifest)
}

pub(in super::super) fn handle_sandbox_prepare(object: &Map<String, Value>) -> Result<Value> {
    let source = Path::new(required_str(object, "sourceDirectory")?)
        .canonicalize()
        .map_err(|_| anyhow!("sandbox_source_directory_invalid"))?;
    ensure!(source.is_dir(), "sandbox_source_directory_invalid");
    let repo = PathBuf::from(
        git_text(&source, &["rev-parse", "--show-toplevel"])
            .map_err(|_| anyhow!("sandbox_git_repository_required"))?,
    )
    .canonicalize()?;
    let prefix = source.strip_prefix(&repo)?;
    let allowed_paths: Vec<String> = object
        .get("allowedPaths")
        .map(|paths| serde_json::from_value(paths.clone()))
        .transpose()
        .map_err(|_| anyhow!("invalid_allowed_paths"))?
        .unwrap_or_default();
    for path in &allowed_paths {
        ensure!(
            !path.trim().is_empty()
                && !path.contains('\\')
                && Path::new(path)
                    .components()
                    .all(|c| matches!(c,Component::Normal(name) if name!=".git")),
            "invalid_allowed_paths"
        );
    }
    let home = portable_data_dir()?.canonicalize()?;
    ensure!(!home.starts_with(&repo), "sandbox_source_directory_invalid");
    let id = uuid::Uuid::new_v4().simple().to_string();
    let dir = root_dir()?.join(&id);
    fs::create_dir(&dir)?;
    let tree = dir.join("worktree");
    let result = (|| -> Result<Value> {
        File::create_new(dir.join("lock"))?;
        let snapshot = snapshot_tree(&repo, &dir)?;
        run(git(&repo)
            .args(["worktree", "add", "--detach", "--no-checkout"])
            .arg(&tree)
            .arg("HEAD"))?;
        run(git(&tree).args(["read-tree", "--reset", "-u", &snapshot]))?;
        ensure!(unsafe_links(&tree)?.is_empty(), "sandbox_unsafe_symlink");
        run(git(&tree).args([
            "commit",
            "--allow-empty",
            "--no-gpg-sign",
            "-m",
            "Isolated workspace baseline",
        ]))?;
        let cwd = tree.join(prefix);
        fs::create_dir_all(&cwd)?;
        let manifest = Sandbox {
            sandbox_id: id.clone(),
            conversation_id: optional_str(object, "conversationId").map(str::to_owned),
            specialist: optional_str(object, "specialist").map(str::to_owned),
            repo_root: repo.clone(),
            source_directory: source.clone(),
            worktree_root: tree.clone(),
            working_directory: cwd
                .to_str()
                .ok_or_else(|| anyhow!("sandbox_path_encoding_invalid"))?
                .to_owned(),
            baseline_commit: git_text(&tree, &["rev-parse", "HEAD"])?,
            allowed_paths,
            promoted: false,
            verified_tree: None,
            lock: None,
        };
        save(&manifest)?;
        Ok(
            json!({"sandboxId":id,"workingDirectory":cwd,"baselineCommit":manifest.baseline_commit,"allowedPaths":manifest.allowed_paths}),
        )
    })();
    if result.is_err() {
        if tree.exists() {
            let _ = run(git(&repo)
                .args(["worktree", "remove", "--force"])
                .arg(&tree));
        }
        let _ = fs::remove_dir_all(dir);
    }
    result
}

struct Inspection {
    snapshot: String,
    changed: Vec<String>,
    violations: Vec<String>,
    patch: Vec<u8>,
    stat: String,
}

impl Inspection {
    fn project(self, manifest: &Sandbox) -> Value {
        let promotable = !manifest.promoted
            && self.violations.is_empty()
            && !self.changed.is_empty()
            && manifest
                .verified_tree
                .as_ref()
                .is_none_or(|tree| tree == &self.snapshot);
        json!({"sandboxId":manifest.sandbox_id,"specialist":manifest.specialist,"workingDirectory":manifest.working_directory,
            "changedFiles":self.changed,"diffStat":self.stat,"scopeViolations":self.violations,"patch":String::from_utf8_lossy(&self.patch),
            "promotable":promotable,"promoted":manifest.promoted})
    }
}

fn inspection(manifest: &Sandbox) -> Result<Inspection> {
    let root = &manifest.worktree_root;
    let mut violations = unsafe_links(root)?;
    let snapshot = snapshot_tree(
        root,
        root.parent()
            .ok_or_else(|| anyhow!("sandbox_worktree_missing"))?,
    )?;
    // The scope check and binary patch must describe the same immutable tree,
    // including both paths of any rename and filenames containing newlines.
    let diff = |options: &[&str]| {
        run(git(root)
            .args([
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--no-renames",
                "--src-prefix=a/",
                "--dst-prefix=b/",
            ])
            .args(options)
            .args([&manifest.baseline_commit, &snapshot])
            .arg("--"))
    };
    let names = diff(&["--name-only", "-z"])?;
    let mut changed = Vec::new();
    let prefix = manifest
        .source_directory
        .strip_prefix(&manifest.repo_root)?;
    for raw in names.split(|b| *b == 0).filter(|name| !name.is_empty()) {
        let name =
            std::str::from_utf8(raw).map_err(|_| anyhow!("sandbox_path_encoding_invalid"))?;
        let path = Path::new(name);
        let permitted = path.strip_prefix(prefix).is_ok_and(|rel| {
            manifest.allowed_paths.is_empty()
                || manifest
                    .allowed_paths
                    .iter()
                    .any(|allowed| rel.starts_with(allowed))
        });
        if !permitted {
            violations.push(format!("out_of_scope:{name}"));
        }
        if root.join(path).is_symlink()
            || path
                .ancestors()
                .any(|part| manifest.repo_root.join(part).is_symlink())
        {
            violations.push(format!("unsafe_symlink:{name}"));
        }
        changed.push(name.to_owned());
    }
    Ok(Inspection {
        snapshot: snapshot.clone(),
        changed,
        violations,
        patch: diff(&["--binary", "--full-index"])?,
        stat: String::from_utf8_lossy(&diff(&["--stat"])?)
            .trim()
            .to_owned(),
    })
}

pub(super) fn inspect(manifest: &Sandbox) -> Result<Value> {
    Ok(inspection(manifest)?.project(manifest))
}

fn verification_args(object: &Map<String, Value>) -> Result<Option<Vec<String>>> {
    let args = object.get("verifyArgs");
    let command = object.get("verifyCommand");
    if args.is_none() && command.is_none() {
        return Ok(None);
    }
    let mut argv: Vec<String> = match (command, args) {
        (Some(Value::String(program)), _) => vec![program.to_owned()],
        (Some(Value::Array(_)), None) | (None, Some(_)) => Vec::new(),
        _ => return Err(anyhow!("invalid_verify_command")),
    };
    let values = args.or_else(|| command.filter(|c| c.is_array()));
    if let Some(values) = values {
        argv.extend(
            serde_json::from_value::<Vec<String>>(values.clone())
                .map_err(|_| anyhow!("invalid_verify_command"))?,
        );
    }
    let program = argv
        .first()
        .ok_or_else(|| anyhow!("invalid_verify_command"))?;
    ensure!(
        !program.trim().is_empty()
            && !program.contains(char::is_whitespace)
            && !argv.iter().any(|arg| arg.contains('\0')),
        "invalid_verify_command"
    );
    Ok(Some(argv))
}

pub(in super::super) fn handle_sandbox_inspect(object: &Map<String, Value>) -> Result<Value> {
    let mut manifest = scoped(object)?;
    let Some(args) = verification_args(object)? else {
        return inspect(&manifest);
    };
    let cwd = Path::new(&manifest.working_directory);
    ensure!(
        cwd.canonicalize()? == cwd && unsafe_links(&manifest.worktree_root)?.is_empty(),
        "sandbox_unsafe_symlink"
    );
    manifest.verified_tree = Some(String::new());
    save(&manifest)?;
    let mut cmd = Command::new(&args[0]);
    configure_untrusted_agent_command(&mut cmd);
    let outcome = cmd
        .args(&args[1..])
        .current_dir(cwd)
        .env("LICOUP_HOME", portable_data_dir()?)
        .output();
    let (exit_code, ok, output) = match outcome {
        Ok(out) => (
            out.status.code(),
            out.status.success(),
            String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned(),
        ),
        Err(_) => (
            None,
            false,
            "Verification command could not be started.".to_owned(),
        ),
    };
    let report = inspection(&manifest)?;
    if ok {
        manifest.verified_tree = Some(report.snapshot.clone());
        save(&manifest)?;
    }
    let mut result = report.project(&manifest);
    result["verification"] = json!({"exitCode":exit_code,"ok":ok,"output":output});
    Ok(result)
}

pub(in super::super) fn handle_sandbox_promote(
    store: &ConversationStore,
    object: &Map<String, Value>,
) -> Result<Value> {
    let mut manifest = scoped(object)?;
    ensure!(!manifest.promoted, "sandbox_already_promoted");
    let conversation =
        optional_str(object, "conversationId").or(manifest.conversation_id.as_deref());
    if let Some(id) = conversation {
        store.get(id)?;
    }
    let report = inspection(&manifest)?;
    ensure!(report.violations.is_empty(), "sandbox_scope_violation");
    ensure!(
        !report.changed.is_empty() && !report.patch.is_empty(),
        "sandbox_empty_diff"
    );
    ensure!(
        manifest
            .verified_tree
            .as_ref()
            .is_none_or(|tree| tree == &report.snapshot),
        "sandbox_verification_failed"
    );
    ensure!(
        manifest.repo_root.canonicalize()? == manifest.repo_root,
        "sandbox_source_directory_invalid"
    );
    let mut patch = tempfile::tempfile()?;
    use std::io::{Seek, Write};
    patch.write_all(&report.patch)?;
    for check in [true, false] {
        patch.rewind()?;
        let mut cmd = git(&manifest.repo_root);
        cmd.args(["apply", "--binary", "--whitespace=nowarn"]);
        if check {
            cmd.arg("--check");
        }
        run(cmd.stdin(Stdio::from(patch.try_clone()?))).map_err(|_| anyhow!("git_apply_failed"))?;
    }
    manifest.promoted = true;
    save(&manifest)?;
    if let Some(id) = conversation {
        let meta = json!({"kind":"dynamic-room.sandbox.promoted","sandboxId":manifest.sandbox_id,
            "specialist":manifest.specialist,"promotedFiles":report.changed});
        store.append_event(
            id,
            None,
            EventKind::Availability,
            &[
                part(EventPartKind::Metadata, meta.to_string()),
                part(
                    EventPartKind::Text,
                    format!(
                        "The assistant promoted {} file(s) from the isolated workspace.",
                        report.changed.len()
                    ),
                ),
            ],
            Some("dynamic-room.sandbox.promoted"),
            None,
            true,
        )?;
    }
    Ok(json!({"ok":true,"sandboxId":manifest.sandbox_id,"promotedFiles":report.changed}))
}

pub(in super::super) fn handle_sandbox_discard(object: &Map<String, Value>) -> Result<Value> {
    let id = required_str(object, "sandboxId")?;
    let manifest = scoped(object)?;
    run(git(&manifest.repo_root)
        .args(["worktree", "remove", "--force"])
        .arg(&manifest.worktree_root))?;
    fs::remove_dir_all(root_dir()?.join(id))?;
    Ok(json!({"ok":true,"sandboxId":id}))
}
