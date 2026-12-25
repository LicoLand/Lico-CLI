use super::*;
use std::io::Cursor;
use std::sync::{Condvar, mpsc};
use std::time::Duration;

struct FrameWriter {
    partial: Vec<u8>,
    frames: mpsc::Sender<Value>,
}

impl Write for FrameWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        for &byte in bytes {
            if byte == b'\n' {
                let frame = serde_json::from_slice(&self.partial)?;
                self.frames.send(frame).map_err(io::Error::other)?;
                self.partial.clear();
            } else {
                self.partial.push(byte);
            }
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn input(requests: &[Value]) -> Cursor<Vec<u8>> {
    let mut bytes = Vec::new();
    for request in requests {
        serde_json::to_writer(&mut bytes, request).unwrap();
        bytes.push(b'\n');
    }
    Cursor::new(bytes)
}

fn execute_request(id: &str, args: &[&str]) -> Value {
    json!({
        "jsonrpc": "2.0", "id": id,
        "method": "cli.execute", "params": {"args": args},
    })
}

#[test]
fn blocked_scan_quota_and_key_migration_leave_the_same_rpc_frame_loop_responsive() {
    crate::test_ports::ensure_installed();
    for request in [
        execute_request("blocked", &["resource-usage", "scan"]),
        execute_request("blocked", &["provider-quota", "snapshot", "--json"]),
        execute_request("blocked", &["llm-gateway", "credentials", "migrate"]),
    ] {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let worker_gate = Arc::clone(&gate);
        let (started, observed_start) = mpsc::channel();
        let (frames, observed_frames) = mpsc::channel();
        let worker_executor: Arc<Executor> = Arc::new(move |command| {
            assert!(matches!(
                command.path().as_slice(),
                ["resource-usage", "scan"]
                    | ["provider-quota", "snapshot"]
                    | ["llm-gateway", "credentials", "migrate"]
            ));
            // The JSON-RPC 2.0 wire carries no data-root selection, so the
            // worker observes no portable-root override.
            assert!(lico_foundation::platform::paths::portable_data_dir_override_path().is_none());
            started.send(()).unwrap();
            let (lock, changed) = &*worker_gate;
            let mut released = lock.lock().unwrap();
            while !*released {
                released = changed.wait(released).unwrap();
            }
            Ok(HostCliOutcome::Json(json!({"status": "completed"})))
        });
        let fallback = Arc::clone(&worker_executor);
        let server = std::thread::spawn(move || {
            super::super::serve_stdio_rpc_inner(
                input(&[request, execute_request("light", &["synthetic-light"])]),
                FrameWriter {
                    partial: Vec::new(),
                    frames,
                },
                move |args, root| {
                    if args[0] != "synthetic-light" {
                        let _guard = PortableDataDirOverrideGuard::set(root);
                        return fallback(admit_rpc_command(args)?);
                    }
                    assert!(
                        lico_foundation::platform::paths::portable_data_dir_override_path()
                            .is_none()
                    );
                    Ok(HostCliOutcome::Json(json!({"status": "responsive"})))
                },
                None,
                None,
                false,
                Workers {
                    handles: Vec::new(),
                    execute: worker_executor,
                },
            )
        });
        // Test-only bounds detect a blocked server without leaving its gate
        // held on failure. Production workers have no wait deadline.
        let started = observed_start.recv_timeout(Duration::from_secs(5));
        let first = observed_frames.recv_timeout(Duration::from_secs(5));
        let (lock, changed) = &*gate;
        *lock.lock().unwrap() = true;
        changed.notify_all();
        server.join().unwrap().unwrap();
        assert!(started.is_ok(), "the blocking command must actually start");
        let first = first.expect("a later frame must respond while the gate is held");
        assert_eq!(first["id"], "light");
        assert_eq!(first["result"]["json"]["status"], "responsive");
        let completed = observed_frames.recv().unwrap();
        assert_eq!(completed["id"], "blocked");
        assert_eq!(completed["result"]["json"]["status"], "completed");
    }
}

#[test]
fn blocking_command_admission_is_exact_and_rejects_invalid_arguments() {
    let args = |values: &[&str]| {
        values
            .iter()
            .map(|value| (*value).to_owned())
            .collect::<Vec<_>>()
    };
    assert!(admit(&args(&["targets", "add"])).unwrap().is_none());
    assert!(
        admit(&args(&["llm-gateway", "credentials", "create"]))
            .unwrap()
            .is_none()
    );
    assert!(
        admit(&args(&[
            "llm-gateway",
            "credentials",
            "migrate",
            "unexpected"
        ]))
        .is_err()
    );
    assert!(admit(&args(&["targets", "scan", "--unexpected", "true"])).is_err());
    assert!(admit(&args(&["targets", "scan", "--stdin-json", "not-json"])).is_err());
}

#[test]
fn ordinary_commands_stay_on_the_ordered_lane() {
    let owner = std::thread::current().id();
    let output = super::super::serve_stdio_rpc_inner(
        input(&[execute_request(
            "ordered",
            &["llm-gateway", "credentials", "list"],
        )]),
        Vec::new(),
        |_, _| {
            assert_eq!(std::thread::current().id(), owner);
            Ok(HostCliOutcome::Json(json!({"status": "ordered"})))
        },
        None,
        None,
        false,
        Workers {
            handles: Vec::new(),
            execute: Arc::new(|_| panic!("unrelated command reached worker")),
        },
    )
    .unwrap();
    let frame: Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(frame["result"]["json"]["status"], "ordered");
}

#[test]
fn trailing_json_flag_is_normalized_before_admission() {
    crate::test_ports::ensure_installed();
    for args in [
        vec![
            "agent-hub".to_string(),
            "catalog".to_string(),
            "--json".to_string(),
        ],
        vec![
            "agent-usage".to_string(),
            "report".to_string(),
            "--limit".to_string(),
            "10".to_string(),
            "--json".to_string(),
        ],
        vec![
            "targets".to_string(),
            "scan".to_string(),
            "--include-accessible-environments".to_string(),
            "true".to_string(),
            "--json".to_string(),
        ],
    ] {
        assert!(
            super::admit(&args)
                .expect("admission must succeed")
                .is_some(),
            "args must admit: {args:?}"
        );
    }
}

#[test]
fn update_worker_replies_once_to_empty_id_and_never_to_notification() {
    crate::test_ports::ensure_installed();
    use std::sync::atomic::{AtomicUsize, Ordering};
    for failure in [false, true] {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let frames = super::super::serve_stdio_rpc_inner(
            input(&[
                json!({"jsonrpc":"2.0","id":"","method":"update.status","params":{}}),
                json!({"jsonrpc":"2.0","method":"update.status","params":{}}),
            ]),
            Vec::new(),
            |_, _| panic!("expected worker"),
            None,
            None,
            false,
            Workers {
                handles: Vec::new(),
                execute: Arc::new(move |cmd| {
                    assert_eq!(cmd.path().as_slice(), ["update", "status"]);
                    count.fetch_add(1, Ordering::SeqCst);
                    if failure {
                        anyhow::bail!("synthetic refusal");
                    }
                    Ok(HostCliOutcome::Json(json!({"ok":true})))
                }),
            },
        )
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let reply: Value = serde_json::from_slice(&frames).unwrap();
        assert_eq!(reply.get("id"), Some(&json!("")));
        assert_eq!(reply.get("error").is_some(), failure);
        assert_eq!(reply.get("result").is_some(), !failure);
    }
}
