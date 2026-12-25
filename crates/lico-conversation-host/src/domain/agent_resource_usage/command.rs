//! Local target discovery and desktop client identity for Metera's resource report.

use crate::domain::targets;
use agent_statistics::resource::scan_with_discovery;
use anyhow::Result;
use serde_json::Value;
use std::borrow::Cow;

/// The process owner applies only to live scans without an explicit PID.
/// Keep injected snapshots borrowed; they can be much larger than the report.
fn effective_params(params: &Value, owner: impl FnOnce() -> Option<u32>) -> Cow<'_, Value> {
    if [
        "clientPid",
        "client-pid",
        "processes",
        "processSnapshotJson",
    ]
    .iter()
    .all(|key| params.get(key).is_none())
        && let Some(pid) = owner()
    {
        let mut params = Value::Object(params.as_object().cloned().unwrap_or_default());
        params["clientPid"] = Value::from(pid);
        return Cow::Owned(params);
    }
    Cow::Borrowed(params)
}

/// Scans running agent processes and reports their resource usage.
pub fn scan(params: &Value) -> Result<Value> {
    let params = effective_params(params, || {
        lico_foundation::platform::launch::options().owner_pid
    });
    scan_with_discovery(&params, || {
        targets::scan_targets_with_params(&crate::target_port::agent_target_port(), &params)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn client_pid_fallback_is_live_only_and_validated_by_metera() {
        let live = json!({"targets": []});
        let invalid = effective_params(&live, || Some(1));
        assert_eq!(
            scan(&invalid).unwrap_err().to_string(),
            "invalid client pid"
        );
        for key in [
            "clientPid",
            "client-pid",
            "processes",
            "processSnapshotJson",
        ] {
            let params = json!({key: null});
            assert_eq!(
                &*effective_params(&params, || panic!("unexpected owner lookup")),
                &params
            );
        }
    }

    fn injected_targets_json() -> String {
        serde_json::to_string(&[
            json!({"target": "codex", "label": "Codex", "binaryPath": null}),
            json!({"target": "claude-code", "label": "Claude Code", "binaryPath": null}),
            json!({"target": "openclaw", "label": "OpenClaw", "binaryPath": null}),
        ])
        .unwrap()
    }

    fn snapshot(pid: i64, name: &str, rss: u64) -> Value {
        json!({
            "pid": pid,
            "name": name,
            "rssBytes": rss,
            "diskReadBytes": 1000,
            "diskWriteBytes": 2000,
        })
    }

    #[test]
    fn explicit_targets_skip_discovery_and_client_has_independent_counters() {
        for (key, targets, pid_key, pid) in [
            ("targets", json!([]), "client-pid", json!("20")),
            ("targetsJson", json!([]), "clientPid", json!(20)),
            ("targetsJson", json!("[]"), "clientPid", json!("20")),
        ] {
            let process = snapshot(20, "LicoUp", 104857600);
            let mut params = json!({"processSnapshotJson": [process.clone()]});
            params[key] = targets;
            params[pid_key] = pid;
            let report =
                scan_with_discovery(&params, || panic!("unexpected target discovery")).unwrap();
            assert_eq!(report["client"], process);
            assert_eq!(report["summary"]["totalRssBytes"], 0);
            assert!(report["host"].get("totalMemoryBytes").is_some());
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            assert!(report["host"]["totalMemoryBytes"].as_u64().unwrap() > 0);
        }
    }

    #[test]
    fn missing_client_process_is_null_and_invalid_pid_is_rejected() {
        let mut params = json!({"processSnapshotJson": [], "targets": []});
        for pid in [None, Some(json!(20))] {
            if let Some(pid) = pid {
                params["clientPid"] = pid;
            }
            assert_eq!(scan(&params).unwrap()["client"], Value::Null);
        }
        for pid in [json!(1), json!(-1), json!("no")] {
            params["clientPid"] = pid;
            assert!(scan(&params).is_err());
        }
    }

    #[test]
    fn scan_reports_running_and_idle_agents_from_injected_snapshots() {
        let state_root =
            std::env::temp_dir().join(format!("licoup-resource-scan-{}", uuid::Uuid::new_v4()));
        let params = json!({
            "stateRoot": state_root,
            "targetsJson": injected_targets_json(),
            "processSnapshotJson": serde_json::to_string(&[
                snapshot(10, "codex", 4096),
                snapshot(20, "Finder", 512),
            ]).unwrap(),
        });
        let report = scan(&params).unwrap();
        let _ = std::fs::remove_dir_all(&state_root);
        assert_eq!(report["ok"], true);
        assert_eq!(
            report["schemaVersion"],
            agent_statistics::resource::RESOURCE_USAGE_SCHEMA_VERSION
        );
        let agents = report["agents"].as_array().unwrap();
        assert_eq!(agents.len(), 3);
        let codex = agents.iter().find(|a| a["target"] == "codex").unwrap();
        assert_eq!(codex["running"], true);
        assert_eq!(codex["totalRssBytes"], 4096);
        assert_eq!(codex["totalDiskReadBytes"], 1000);
        assert_eq!(codex["totalDiskWriteBytes"], 2000);
        assert_eq!(codex["processes"][0]["pid"], 10);
        let openclaw = agents.iter().find(|a| a["target"] == "openclaw").unwrap();
        assert_eq!(openclaw["running"], false);
        assert_eq!(openclaw["totalRssBytes"], 0);
        assert_eq!(openclaw["totalDiskReadBytes"], Value::Null);
        assert_eq!(report["summary"]["runningAgentCount"], 1);
        assert_eq!(report["summary"]["totalRssBytes"], 4096);
    }

    #[test]
    fn scan_supports_none_io_counters() {
        let state_root = std::env::temp_dir().join(format!(
            "licoup-resource-scan-none-{}",
            uuid::Uuid::new_v4()
        ));
        let params = json!({
            "stateRoot": state_root,
            "targetsJson": injected_targets_json(),
            "processSnapshotJson": serde_json::to_string(&[
                json!({"pid": 1, "name": "codex", "rssBytes": 10})
            ]).unwrap(),
        });
        let report = scan(&params).unwrap();
        let _ = std::fs::remove_dir_all(&state_root);
        let codex = report["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["target"] == "codex")
            .unwrap();
        assert_eq!(codex["totalDiskReadBytes"], Value::Null);
        assert_eq!(codex["totalDiskWriteBytes"], Value::Null);
    }
}
