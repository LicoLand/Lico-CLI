use super::snapshot::{Mode, Snapshot};
use super::{Sandbox, inspection, save, scoped, unsafe_links};
use anyhow::{Result, anyhow, ensure};
use licoup_foundation::platform::{
    file_security::read_existing_private_text_bounded,
    process_supervisor::{
        IO_THREAD_EXIT_GRACE, SupervisedChild, configure_untrusted_agent_command, join_bounded,
    },
};
use serde_json::{Map, Value, json};
use std::io::{self, Read};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const MAX_OUTPUT: usize = 64 * 1024;
const VERIFY_TIMEOUT: Duration = Duration::from_secs(600);

pub(super) struct Profile {
    argv: Vec<String>,
    attempted: Option<String>,
}

impl Sandbox {
    fn home(&self) -> Result<&Path> {
        self.worktree_root
            .ancestors()
            .nth(3)
            .ok_or_else(|| anyhow!("sandbox_manifest_corrupt"))
    }

    pub(super) fn permits(&self, snapshot: &str) -> bool {
        match self.verified_tree.as_deref() {
            Some(tree) => tree == snapshot,
            None => self.required_profile.is_none(),
        }
    }

    pub(super) fn invalidate(&mut self) -> Result<()> {
        self.verified_tree = Some(String::new());
        save(self)
    }

    fn record_success(&mut self, tree: &str) -> Result<()> {
        self.verified_tree = Some(tree.to_owned());
        save(self).inspect_err(|_| self.verified_tree = Some(String::new()))
    }
}

fn profile_argv(home: &Path, id: &str) -> Result<Vec<String>> {
    let registry =
        read_existing_private_text_bounded(&home.join("prism-verify-profiles.json"), 64 * 1024)?
            .ok_or_else(|| anyhow!("prism_contract_unavailable"))?;
    let mut profiles: Map<String, Value> = serde_json::from_str(&registry)?;
    let argv: Vec<String> = serde_json::from_value(
        profiles
            .remove(id)
            .ok_or_else(|| anyhow!("prism_contract_unavailable"))?,
    )?;
    ensure!(
        argv.first().is_some_and(|s| Path::new(s).is_absolute())
            && argv.iter().all(|s| !s.contains('\0')),
        "prism_contract_unavailable"
    );
    Ok(argv)
}

pub(super) fn bind(manifest: &mut Sandbox, requested: Option<&str>) -> Result<()> {
    if let Some(required) = &manifest.required_profile {
        ensure!(
            requested == Some(required.as_str()),
            "sandbox_verify_required"
        );
    }
    if let Some(id) = requested {
        let argv = profile_argv(manifest.home()?, id)
            .map_err(|_| anyhow!("prism_contract_unavailable"))?;
        manifest.required_profile = Some(id.to_owned());
        manifest.profile = Some(Profile {
            argv,
            attempted: None,
        });
        manifest.invalidate()?;
    }
    Ok(())
}

fn verification_args(object: &Map<String, Value>) -> Result<Vec<String>> {
    let args = object.get("verifyArgs");
    let command = object.get("verifyCommand");
    let mut argv = match (command, args) {
        (Some(Value::String(program)), _) => vec![program.clone()],
        (Some(Value::Array(_)), None) | (None, Some(Value::Array(_))) => Vec::new(),
        _ => return Err(anyhow!("invalid_verify_command")),
    };
    if let Some(values) = args.or_else(|| command.filter(|v| v.is_array())) {
        argv.extend(
            serde_json::from_value::<Vec<String>>(values.clone())
                .map_err(|_| anyhow!("invalid_verify_command"))?,
        );
    }
    ensure!(
        !argv.is_empty()
            && argv
                .iter()
                .all(|s| !s.trim().is_empty() && !s.contains('\0')),
        "invalid_verify_command"
    );
    Ok(argv)
}

struct Outcome {
    ok: bool,
    code: Option<i32>,
    output: String,
    truncated: bool,
    timed_out: bool,
}

fn drain(mut reader: impl Read) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .by_ref()
        .take(MAX_OUTPUT as u64 + 1)
        .read_to_end(&mut bytes)?;
    // Keep draining after the display limit; closing a busy pipe can change
    // the verifier's exit status or leave the process blocked.
    io::copy(&mut reader, &mut io::sink())?;
    Ok(bytes)
}

fn execute(cmd: &mut Command, timeout: Duration) -> Result<Outcome> {
    let mut child = SupervisedChild::spawn(
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    )?;
    let stdout = child.stdout().ok_or_else(|| anyhow!("missing stdout"))?;
    let stderr = child.stderr().ok_or_else(|| anyhow!("missing stderr"))?;
    let stdout = thread::spawn(move || drain(stdout));
    let stderr = thread::spawn(move || drain(stderr));
    let exited = child.wait_for_natural_exit(Some(Instant::now() + timeout));
    let status = child.terminate_tree();
    let stdout = join_bounded(stdout, IO_THREAD_EXIT_GRACE);
    let stderr = join_bounded(stderr, IO_THREAD_EXIT_GRACE);
    let failure = |_| anyhow!("sandbox_verification_failed");
    let timed_out = !exited.map_err(failure)?;
    let status = status.map_err(failure)?;
    let mut bytes = stdout.map_err(failure)??;
    bytes.extend(stderr.map_err(failure)??);
    let truncated = bytes.len() > MAX_OUTPUT;
    bytes.truncate(MAX_OUTPUT);
    let mut output = String::from_utf8_lossy(&bytes).into_owned();
    let truncated = truncated || output.len() > MAX_OUTPUT;
    output.truncate(output.floor_char_boundary(MAX_OUTPUT));
    Ok(Outcome {
        ok: !timed_out && status.is_some_and(|s| s.success()),
        code: status.and_then(|s| s.code()),
        output,
        truncated,
        timed_out,
    })
}

fn run(manifest: &Sandbox, argv: &[String]) -> Result<Outcome> {
    let cwd = Path::new(&manifest.working_directory);
    ensure!(
        cwd.is_dir()
            && cwd.canonicalize()? == cwd
            && unsafe_links(&manifest.worktree_root)?.is_empty(),
        "sandbox_unsafe_symlink"
    );
    let mut command = Command::new(&argv[0]);
    configure_untrusted_agent_command(&mut command);
    command
        .args(&argv[1..])
        .current_dir(cwd)
        .env("LICOUP_HOME", manifest.home()?);
    Ok(
        execute(&mut command, VERIFY_TIMEOUT).unwrap_or_else(|_| Outcome {
            ok: false,
            code: None,
            output: "Verification command could not be completed.".to_owned(),
            truncated: false,
            timed_out: false,
        }),
    )
}

pub(in super::super) fn verify(request: &Value) -> Result<Value> {
    let object = request
        .as_object()
        .ok_or_else(|| anyhow!("invalid_request"))?;
    let argv = verification_args(object)?;
    let mut manifest = scoped(object)?;
    ensure!(!manifest.promoted, "sandbox_already_promoted");
    ensure!(
        manifest.required_profile.is_none(),
        "sandbox_verify_required"
    );
    manifest.invalidate()?;
    let before = Snapshot::capture(&manifest, Mode::Effect)?.tree;
    let outcome = run(&manifest, &argv)?;
    let report = inspection(&manifest, Mode::Effect)?;
    let drift = report.snapshot != before;
    let ok = outcome.ok && !drift;
    if ok {
        manifest.record_success(&report.snapshot)?;
    }
    if let Some(conv_id) =
        super::optional_str(object, "conversationId").or(manifest.conversation_id.as_deref())
        && let Ok(home) = manifest.home()
        && let Ok(gov) =
            licoup_conversation::governance::GovernanceHub::open_for_portable_root(home)
    {
        let _ = gov.record_verification(
            conv_id,
            &argv.join(" "),
            &report.snapshot,
            if ok { "pass" } else { "fail" },
            Some(conv_id),
        );
    }
    let mut result = report.project(&manifest);
    result["verification"] = json!({"exitCode":outcome.code, "ok":ok, "output":outcome.output,
        "truncated":outcome.truncated, "timedOut":outcome.timed_out, "snapshotChanged":drift});
    Ok(result)
}

pub(in super::super) fn verify_stop(manifest: &mut Sandbox) -> Result<Value> {
    if manifest.required_profile.is_none() {
        return super::inspect_lease(manifest);
    }
    let before = inspection(manifest, Mode::Effect)?;
    if !before.violations.is_empty() {
        manifest.invalidate()?;
        return Ok(before.project(manifest));
    }
    if manifest.permits(&before.snapshot) {
        return Ok(before.project(manifest));
    }
    if manifest.verified_tree.as_deref() != Some("") {
        manifest.invalidate()?;
    }
    let profile = manifest
        .profile
        .as_mut()
        .ok_or_else(|| anyhow!("sandbox_verify_required"))?;
    ensure!(
        profile.attempted.as_ref() != Some(&before.snapshot),
        "sandbox_verify_required"
    );
    profile.attempted = Some(before.snapshot.clone());
    let argv = profile.argv.clone();
    ensure!(run(manifest, &argv)?.ok, "sandbox_verify_required");
    let report = inspection(manifest, Mode::Effect)?;
    ensure!(
        report.snapshot == before.snapshot && report.violations.is_empty(),
        "sandbox_verify_required"
    );
    manifest.record_success(&report.snapshot)?;
    Ok(report.project(manifest))
}

#[cfg(all(test, unix))]
#[test]
fn timeout_cannot_issue_a_success_receipt() {
    let home = tempfile::tempdir().unwrap();
    licoup_foundation::platform::file_security::ensure_private_dir(home.path()).unwrap();
    let mut sleep = Command::new("/bin/sleep");
    sleep
        .arg("5")
        .env("LICOUP_HOME", home.path())
        .current_dir(home.path());
    let outcome = execute(&mut sleep, Duration::from_millis(25)).unwrap();
    assert!(outcome.timed_out);
    assert!(!outcome.ok);
}
