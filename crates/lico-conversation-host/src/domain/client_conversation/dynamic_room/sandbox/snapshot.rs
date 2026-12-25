use super::{Sandbox, run};
use anyhow::{Result, anyhow, ensure};
use std::fs;
use std::io::{Seek, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tempfile::TempDir;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Mode {
    Observe,
    Effect,
}

pub(super) struct Snapshot<'a> {
    root: &'a Path,
    scratch: TempDir,
    config: Vec<(String, String)>,
    pub(super) tree: String,
}

pub(super) fn reader(root: &Path) -> Command {
    let mut git = Command::new("git");
    // In particular, do not inherit Git trace destinations, config injection,
    // object overrides, or a helper that can fetch missing objects on a read.
    git.env_clear();
    for key in [
        "HOME",
        "USERPROFILE",
        "PATH",
        "SYSTEMROOT",
        "WINDIR",
        "XDG_CONFIG_HOME",
        "TMPDIR",
        "TEMP",
        "TMP",
    ] {
        if let Some(value) = std::env::var_os(key) {
            git.env(key, value);
        }
    }
    git.arg("-C")
        .arg(root)
        .args(["-c", "core.fsmonitor=false", "-c", "core.splitIndex=false"])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_ALLOW_PROTOCOL", "");
    git
}

fn git_path(root: &Path, name: &str) -> Result<PathBuf> {
    let bytes =
        run(reader(root).args(["rev-parse", "--path-format=absolute", "--git-path", name]))?;
    let path = std::str::from_utf8(&bytes)?
        .strip_suffix('\n')
        .ok_or_else(|| anyhow!("sandbox_path_encoding_invalid"))?;
    ensure!(
        Path::new(path).is_absolute() && !path.contains(['\r', '\n']),
        "sandbox_path_encoding_invalid"
    );
    Ok(PathBuf::from(path))
}

impl<'a> Snapshot<'a> {
    pub(super) fn capture(manifest: &'a Sandbox, mode: Mode) -> Result<Self> {
        let root = &manifest.worktree_root;
        let scratch = tempfile::tempdir_in(
            root.parent()
                .ok_or_else(|| anyhow!("sandbox_worktree_missing"))?,
        )?;
        let dir = scratch.path();
        // A separate Git directory also isolates shared indexes, hooks, fsmonitor
        // and config changes between the attribute check and staging.
        fs::create_dir_all(dir.join("objects/info"))?;
        fs::create_dir(dir.join("refs"))?;
        fs::create_dir(dir.join("info"))?;
        fs::create_dir(dir.join("hooks"))?;
        fs::write(dir.join("HEAD"), format!("{}\n", manifest.baseline_commit))?;
        fs::write(dir.join("empty"), [])?;
        if manifest.baseline_commit.len() == 64 {
            fs::write(
                dir.join("config"),
                "[core]\nrepositoryformatversion=1\n[extensions]\nobjectformat=sha256\n",
            )?;
        }
        let objects = git_path(root, "objects")?;
        fs::write(
            dir.join("objects/info/alternates"),
            format!("{}\n", objects.display()),
        )?;
        let index = git_path(root, "index")?;
        if index.try_exists()? {
            ensure!(
                index.symlink_metadata()?.is_file(),
                "sandbox_unsafe_symlink"
            );
            fs::copy(&index, dir.join("index"))?;
            // Reading a split index with Git can freshen a shared index's mtime.
            // Only let Git open private copies, including its auxiliary files.
            for entry in fs::read_dir(
                index
                    .parent()
                    .ok_or_else(|| anyhow!("git_command_failed"))?,
            )? {
                let entry = entry?;
                let name = entry.file_name();
                if name.to_string_lossy().starts_with("sharedindex.") {
                    ensure!(entry.file_type()?.is_file(), "sandbox_unsafe_symlink");
                    fs::copy(entry.path(), dir.join(name))?;
                }
            }
        }
        for name in ["info/exclude", "info/attributes"] {
            let path = git_path(root, name)?;
            if path.try_exists()? {
                ensure!(path.symlink_metadata()?.is_file(), "sandbox_unsafe_symlink");
                fs::copy(path, dir.join(name))?;
            }
        }
        let mut config = Vec::new();
        let keys = if mode == Mode::Effect {
            r"^(core|filter)\."
        } else {
            r"^core\."
        };
        for entry in
            run(reader(root).args(["config", "--null", "--get-regexp", keys]))?.split(|b| *b == 0)
        {
            let Some(pos) = entry.iter().position(|b| *b == b'\n') else {
                continue;
            };
            let (key, value) = (&entry[..pos], &entry[pos + 1..]);
            let Ok(key) = std::str::from_utf8(key) else {
                continue;
            };
            if matches!(
                key,
                "core.filemode"
                    | "core.ignorecase"
                    | "core.autocrlf"
                    | "core.eol"
                    | "core.symlinks"
                    | "core.precomposeunicode"
                    | "core.attributesfile"
                    | "core.excludesfile"
            ) || (mode == Mode::Effect && key.starts_with("filter."))
            {
                config.push((key.to_owned(), std::str::from_utf8(value)?.to_owned()));
            }
        }
        let mut snapshot = Self {
            root,
            scratch,
            config,
            tree: String::new(),
        };
        if mode == Mode::Observe {
            snapshot.refuse_filters()?;
        }
        run(snapshot.git().args(["add", "-A", "--", "."]))?;
        snapshot.tree = String::from_utf8(run(snapshot.git().arg("write-tree"))?)?
            .trim()
            .to_owned();
        Ok(snapshot)
    }

    pub(super) fn git(&self) -> Command {
        let mut git = reader(self.root);
        let dir = self.scratch.path();
        git.env("GIT_DIR", dir)
            .env("GIT_WORK_TREE", self.root)
            .env("GIT_CONFIG_GLOBAL", dir.join("empty"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_COUNT", self.config.len().to_string());
        for (i, (key, value)) in self.config.iter().enumerate() {
            git.env(format!("GIT_CONFIG_KEY_{i}"), key)
                .env(format!("GIT_CONFIG_VALUE_{i}"), value);
        }
        git
    }

    fn refuse_filters(&self) -> Result<()> {
        let mut paths = tempfile::tempfile_in(self.scratch.path())?;
        paths.write_all(&run(self.git().args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ]))?)?;
        paths.rewind()?;
        let attrs = run(self
            .git()
            .args(["check-attr", "-z", "--stdin", "filter"])
            .stdin(Stdio::from(paths)))?;
        for value in attrs.split(|b| *b == 0).skip(2).step_by(3) {
            ensure!(
                value == b"unspecified" || value == b"unset",
                "sandbox_verify_required"
            );
        }
        Ok(())
    }
}
